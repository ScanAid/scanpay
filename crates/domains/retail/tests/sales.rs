//! Phase 1 cash sales (04 §8.4; POS-02 to POS-06; CR-V20; V29 and V28 safe
//! defaults) against real PostgreSQL with the real roles: `create_sale`,
//! `tender_sale` and `void_sale` through the POS runner, reading a sale, and
//! the till session close that waits for open sales.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL`. Uses `scanpay_retail_sales_test`. Each
//! test seeds its own users, organization, till, products and devices.

use scanpay_retail::{
    db::{self, SaleLineRequest, SaleReader},
    domain::{sale::ClientFigures, till_session::cash_amount},
};
use scanpay_tx::{
    Cashier, CommandError, Completed, Outcome, SignedIn, authenticate, authenticate_cashier,
    testing::{self, SeededUser},
};
use scanpay_types::{IdempotencyKey, Money, OrganizationId};
use serde_json::Value;
use sqlx::{Connection, PgConnection, PgPool, postgres::PgConnectOptions};
use tokio::sync::OnceCell;
use uuid::Uuid;

static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

async fn options() -> PgConnectOptions {
    PREPARED
        .get_or_init(|| testing::database("scanpay_retail_sales_test"))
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
    till_code: String,
    soda: Uuid,
    bread: Uuid,
}

/// An organization founded by `owner`, a till, and two products: soda K15
/// and bread K25.
async fn shop(owner: &SeededUser) -> Shop {
    let options = options().await;
    let org = testing::seed_organization(&options, owner.user_id, "active").await;
    let till = testing::seed_till(&options, org).await;
    let till_code: String = sqlx::query_scalar("SELECT code FROM retail.tills WHERE id = $1")
        .bind(till)
        .fetch_one(&mut superuser().await)
        .await
        .unwrap();
    Shop {
        org,
        till,
        till_code,
        soda: product(org, "Soda", 1_500, true).await,
        bread: product(org, "Bread", 2_500, true).await,
    }
}

async fn product(org: OrganizationId, name: &str, price: i64, active: bool) -> Uuid {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO retail.products (id, organization_id, name, active, unit_price_minor, \
           currency, created_by_user_id, created_at, updated_at, version) \
         VALUES ($1, $2, $3, $4, $5, 'ZMW', $1, clock_timestamp(), clock_timestamp(), 1)",
    )
    .bind(id)
    .bind(org.as_uuid())
    .bind(name)
    .bind(active)
    .bind(price)
    .execute(&mut superuser().await)
    .await
    .unwrap();
    id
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

fn k(ngwee: i64) -> Money {
    cash_amount(ngwee, "ZMW").unwrap()
}

/// Opens a till session with `float` on the cashier's till.
async fn open_till(pool: &PgPool, cashier: &Cashier, float: i64) -> Uuid {
    let opened = succeeded(
        db::open_till_session(pool, cashier, key(), "req", cashier.till_id(), k(float)).await,
    );
    opened["till_session_id"].as_str().unwrap().parse().unwrap()
}

fn line(product_id: Uuid, quantity: u32) -> SaleLineRequest {
    SaleLineRequest {
        product_id,
        quantity,
    }
}

async fn create(
    pool: &PgPool,
    cashier: &Cashier,
    sale: Uuid,
    lines: &[SaleLineRequest],
) -> Result<Completed, CommandError> {
    db::create_sale(pool, cashier, "req-create", sale, lines).await
}

async fn tender(
    pool: &PgPool,
    cashier: &Cashier,
    key: IdempotencyKey,
    sale: Uuid,
    figures: (i64, i64, i64),
) -> Result<Completed, CommandError> {
    let (payable, received, change) = figures;
    db::tender_sale(
        pool,
        cashier,
        key,
        "req-tender",
        sale,
        ClientFigures {
            payable: k(payable),
            cash_received: k(received),
            change: k(change),
        },
    )
    .await
}

async fn void(
    pool: &PgPool,
    cashier: &Cashier,
    key: IdempotencyKey,
    sale: Uuid,
    reason: &str,
) -> Result<Completed, CommandError> {
    db::void_sale(pool, cashier, key, "req-void", sale, reason).await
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

#[tokio::test]
async fn pos02_pos04_a_sale_is_created_open_then_tendered_in_cash_with_a_receipt_number() {
    let pool = pool().await;
    let owner = user(1).await;
    let shop = shop(&owner).await;
    let cashier_user = member(shop.org, 2, "cashier").await;
    let cashier = at_till(&pool, &cashier_user, shop.org, shop.till).await;
    let session = open_till(&pool, &cashier, 10_000).await;

    let sale = Uuid::now_v7();
    let lines = [line(shop.soda, 2), line(shop.bread, 1)];
    let created = succeeded(create(&pool, &cashier, sale, &lines).await);
    assert_eq!(created["state"], "open");
    assert_eq!(created["payable_minor"], 5_500, "2 × K15 + K25");
    assert_eq!(created["till_session_id"], session.to_string());
    assert_eq!(created["lines"][0]["product_name"], "Soda");
    assert_eq!(created["lines"][0]["line_total_minor"], 3_000);
    assert_eq!(created["receipt_number"], Value::Null);
    let replay = create(&pool, &cashier, sale, &lines).await.unwrap();
    assert!(replay.replayed, "the sale id is the key");

    // A later price change never changes the sale (POS-04: the stored
    // payable amount).
    sqlx::query(
        "UPDATE retail.products SET unit_price_minor = 9_999, version = version + 1 WHERE id = $1",
    )
    .bind(shop.soda)
    .execute(&mut superuser().await)
    .await
    .unwrap();

    let tender_key = key();
    let done = succeeded(tender(&pool, &cashier, tender_key, sale, (5_500, 10_000, 4_500)).await);
    assert_eq!(done["state"], "completed");
    assert_eq!(
        done["receipt_number"],
        format!("B01-{}-000001", shop.till_code)
    );
    assert_eq!(done["tender"]["cash_received_minor"], 10_000);
    assert_eq!(done["tender"]["change_minor"], 4_500);
    assert_eq!(done["tender"]["amount_minor"], 5_500);
    let replay = tender(&pool, &cashier, tender_key, sale, (5_500, 10_000, 4_500))
        .await
        .unwrap();
    assert!(replay.replayed);

    let second = Uuid::now_v7();
    succeeded(create(&pool, &cashier, second, &[line(shop.bread, 1)]).await);
    let done = succeeded(tender(&pool, &cashier, key(), second, (2_500, 2_500, 0)).await);
    assert_eq!(
        done["receipt_number"],
        format!("B01-{}-000002", shop.till_code)
    );

    // Expected cash: float + net retained (V29).
    let current = db::current_till_session(&pool, &cashier)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        expected_cash_of(current.till_session_id).await,
        10_000 + 5_500 + 2_500
    );
    let closed =
        succeeded(db::close_till_session(&pool, &cashier, key(), "req", session, k(18_000)).await);
    assert_eq!(closed["state"], "closed");

    let audited: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM shared.audit_records WHERE organization_id = $1 AND target_id = $2 \
         AND action IN ('create_sale', 'tender_sale')",
    )
    .bind(shop.org.as_uuid())
    .bind(sale)
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(audited, 2);
}

#[tokio::test]
async fn pos02_a_sale_is_refused_for_products_it_cant_sell() {
    let pool = pool().await;
    let owner = user(3).await;
    let shop = shop(&owner).await;
    let cashier = at_till(&pool, &owner, shop.org, shop.till).await;
    open_till(&pool, &cashier, 0).await;
    let retired = product(shop.org, "Old", 100, false).await;
    let other_owner = user(4).await;
    let elsewhere = shop_product_elsewhere(&other_owner).await;
    let dear = product(shop.org, "Dear", 100_000_000, true).await;

    let cases = [
        (vec![line(retired, 1)], "product_inactive"),
        (vec![line(Uuid::now_v7(), 1)], "product_not_found"),
        (vec![line(elsewhere, 1)], "product_not_found"),
        (vec![line(dear, 11)], "amount_out_of_range"),
    ];
    for (lines, code) in cases {
        let sale = Uuid::now_v7();
        assert_eq!(refused(create(&pool, &cashier, sale, &lines).await), code);
        // A stored refusal: the same id gets the same answer.
        assert_eq!(refused(create(&pool, &cashier, sale, &lines).await), code);
    }
    for (lines, code) in [
        (vec![], "empty_sale"),
        (vec![line(shop.soda, 0)], "quantity_invalid"),
        (vec![line(shop.soda, 1); 201], "too_many_lines"),
    ] {
        assert_eq!(
            refused(create(&pool, &cashier, Uuid::now_v7(), &lines).await),
            code
        );
    }
}

async fn shop_product_elsewhere(owner: &SeededUser) -> Uuid {
    shop(owner).await.soda
}

#[tokio::test]
async fn a_sale_id_must_be_a_fresh_uuid_v7() {
    let pool = pool().await;
    let owner = user(5).await;
    let shop = shop(&owner).await;
    let cashier = at_till(&pool, &owner, shop.org, shop.till).await;
    open_till(&pool, &cashier, 0).await;
    let stale = Uuid::from_u128(Uuid::now_v7().as_u128() - ((11u128 * 60 * 1000) << 80));
    let v4 = Uuid::from_u128(0x0193b3a0_0000_4000_8000_000000000001);
    for sale in [stale, v4] {
        assert_eq!(
            refused(create(&pool, &cashier, sale, &[line(shop.soda, 1)]).await),
            "sale_id_invalid"
        );
    }
}

#[tokio::test]
async fn the_same_sale_id_with_other_lines_is_an_idempotency_conflict() {
    let pool = pool().await;
    let owner = user(6).await;
    let shop = shop(&owner).await;
    let cashier = at_till(&pool, &owner, shop.org, shop.till).await;
    open_till(&pool, &cashier, 0).await;
    let sale = Uuid::now_v7();
    succeeded(create(&pool, &cashier, sale, &[line(shop.soda, 1)]).await);
    assert!(matches!(
        create(&pool, &cashier, sale, &[line(shop.soda, 2)]).await,
        Err(CommandError::IdempotencyConflict)
    ));
}

#[tokio::test]
async fn r10_only_the_till_sessions_opener_sells_and_only_while_it_is_open() {
    let pool = pool().await;
    let owner = user(7).await;
    let shop = shop(&owner).await;
    let cashier_user = member(shop.org, 8, "cashier").await;
    let cashier = at_till(&pool, &cashier_user, shop.org, shop.till).await;
    assert_eq!(
        refused(create(&pool, &cashier, Uuid::now_v7(), &[line(shop.soda, 1)]).await),
        "session_closed",
        "no till session yet"
    );
    open_till(&pool, &cashier, 0).await;
    let sale = Uuid::now_v7();
    succeeded(create(&pool, &cashier, sale, &[line(shop.soda, 1)]).await);

    // The owner takes over on another terminal of the same till: count,
    // close and void, never sell.
    let takeover = at_till(&pool, &owner, shop.org, shop.till).await;
    assert_eq!(
        refused(create(&pool, &takeover, Uuid::now_v7(), &[line(shop.soda, 1)]).await),
        "not_permitted"
    );
    assert_eq!(
        refused(tender(&pool, &takeover, key(), sale, (1_500, 1_500, 0)).await),
        "not_permitted"
    );
}

#[tokio::test]
async fn pos04_a_tender_is_checked_against_the_stored_payable_amount() {
    let pool = pool().await;
    let owner = user(9).await;
    let shop = shop(&owner).await;
    let cashier = at_till(&pool, &owner, shop.org, shop.till).await;
    open_till(&pool, &cashier, 0).await;
    let sale = Uuid::now_v7();
    succeeded(create(&pool, &cashier, sale, &[line(shop.soda, 2)]).await);

    for (figures, code) in [
        ((2_000, 5_000, 3_000), "total_mismatch"),
        ((3_000, 5_000, 1_000), "change_mismatch"),
        ((3_000, 2_000, 0), "underpaid"),
    ] {
        let k = key();
        assert_eq!(
            refused(tender(&pool, &cashier, k, sale, figures).await),
            code
        );
        assert_eq!(
            refused(tender(&pool, &cashier, k, sale, figures).await),
            code,
            "stored"
        );
    }
    // Nothing was recorded: the sale is still open and takes a good tender.
    let k = key();
    succeeded(tender(&pool, &cashier, k, sale, (3_000, 5_000, 2_000)).await);
    assert!(matches!(
        tender(&pool, &cashier, k, sale, (3_000, 3_000, 0)).await,
        Err(CommandError::IdempotencyConflict)
    ));
    assert_eq!(
        refused(tender(&pool, &cashier, key(), sale, (3_000, 3_000, 0)).await),
        "sale_not_open"
    );
    assert_eq!(
        refused(tender(&pool, &cashier, key(), Uuid::now_v7(), (3_000, 3_000, 0)).await),
        "sale_not_found"
    );
}

#[tokio::test]
async fn cr_v20_an_open_sale_is_voided_with_a_reason_and_never_gets_a_receipt() {
    let pool = pool().await;
    let owner = user(10).await;
    let shop = shop(&owner).await;
    let cashier_user = member(shop.org, 11, "cashier").await;
    let cashier = at_till(&pool, &cashier_user, shop.org, shop.till).await;
    let session = open_till(&pool, &cashier, 0).await;

    let sale = Uuid::now_v7();
    succeeded(create(&pool, &cashier, sale, &[line(shop.soda, 1)]).await);
    assert_eq!(
        refused(db::close_till_session(&pool, &cashier, key(), "req", session, k(0)).await),
        "open_sales_remain"
    );
    assert_eq!(
        refused(void(&pool, &cashier, key(), sale, "  ").await),
        "reason_required"
    );

    let voided = succeeded(void(&pool, &cashier, key(), sale, " customer left ").await);
    assert_eq!(voided["state"], "voided");
    assert_eq!(voided["void_reason"], "customer left");
    assert_eq!(voided["receipt_number"], Value::Null);
    assert_eq!(
        refused(void(&pool, &cashier, key(), sale, "again").await),
        "sale_not_open"
    );
    assert_eq!(
        testing::refusal_audits(&options().await, shop.org, sale).await,
        vec![("void_sale".to_owned(), "sale_not_open".to_owned())],
        "audited against the sale it named (05 TX-8); a missing reason is refused before \
         any command runs"
    );
    assert_eq!(
        refused(tender(&pool, &cashier, key(), sale, (1_500, 1_500, 0)).await),
        "sale_not_open"
    );

    let done = Uuid::now_v7();
    succeeded(create(&pool, &cashier, done, &[line(shop.soda, 1)]).await);
    succeeded(tender(&pool, &cashier, key(), done, (1_500, 1_500, 0)).await);
    assert_eq!(
        refused(void(&pool, &cashier, key(), done, "late").await),
        "sale_has_tender"
    );

    let closed =
        succeeded(db::close_till_session(&pool, &cashier, key(), "req", session, k(1_500)).await);
    assert_eq!(closed["state"], "closed");
}

#[tokio::test]
async fn v20_a_cashier_voids_only_their_own_sales_and_a_manager_any_on_the_till() {
    let pool = pool().await;
    let owner = user(12).await;
    let shop = shop(&owner).await;
    let first = member(shop.org, 13, "cashier").await;
    let second = member(shop.org, 14, "cashier").await;
    let manager = member(shop.org, 15, "manager").await;
    let cashier = at_till(&pool, &first, shop.org, shop.till).await;
    open_till(&pool, &cashier, 0).await;
    let sale = Uuid::now_v7();
    succeeded(create(&pool, &cashier, sale, &[line(shop.soda, 1)]).await);

    let other_cashier = at_till(&pool, &second, shop.org, shop.till).await;
    assert_eq!(
        refused(void(&pool, &other_cashier, key(), sale, "not mine").await),
        "not_permitted"
    );
    let other_till = testing::seed_till(&options().await, shop.org).await;
    let manager_elsewhere = at_till(&pool, &manager, shop.org, other_till).await;
    assert_eq!(
        refused(void(&pool, &manager_elsewhere, key(), sale, "wrong till").await),
        "not_permitted"
    );
    let takeover = at_till(&pool, &manager, shop.org, shop.till).await;
    let voided = succeeded(void(&pool, &takeover, key(), sale, "cashier went home").await);
    assert_eq!(voided["state"], "voided");
}

#[tokio::test]
async fn r8_another_organizations_sale_is_not_found() {
    let pool = pool().await;
    let (owner_a, owner_b) = (user(16).await, user(17).await);
    let (a, b) = (shop(&owner_a).await, shop(&owner_b).await);
    let cashier_a = at_till(&pool, &owner_a, a.org, a.till).await;
    let cashier_b = at_till(&pool, &owner_b, b.org, b.till).await;
    open_till(&pool, &cashier_a, 0).await;
    open_till(&pool, &cashier_b, 0).await;
    let sale = Uuid::now_v7();
    succeeded(create(&pool, &cashier_a, sale, &[line(a.soda, 1)]).await);

    assert_eq!(
        refused(tender(&pool, &cashier_b, key(), sale, (1_500, 1_500, 0)).await),
        "sale_not_found"
    );
    assert_eq!(
        refused(void(&pool, &cashier_b, key(), sale, "not ours").await),
        "sale_not_found"
    );
    let owner_b_in = signed_in(&pool, &owner_b, b.org).await;
    assert!(
        db::read_sale(&pool, SaleReader::Member(&owner_b_in), sale)
            .await
            .unwrap()
            .is_none()
    );
    // The same device id in organization B is B's own sale.
    succeeded(create(&pool, &cashier_b, sale, &[line(b.soda, 1)]).await);
}

#[tokio::test]
async fn a_sale_is_read_by_members_with_sale_read_and_by_its_own_cashier() {
    let pool = pool().await;
    let owner = user(18).await;
    let shop = shop(&owner).await;
    let cashier_user = member(shop.org, 19, "cashier").await;
    let viewer = member(shop.org, 20, "viewer").await;
    let cashier = at_till(&pool, &cashier_user, shop.org, shop.till).await;
    open_till(&pool, &cashier, 0).await;
    let sale = Uuid::now_v7();
    succeeded(create(&pool, &cashier, sale, &[line(shop.soda, 1)]).await);
    succeeded(tender(&pool, &cashier, key(), sale, (1_500, 2_000, 500)).await);

    let viewer_in = signed_in(&pool, &viewer, shop.org).await;
    let seen = db::read_sale(&pool, SaleReader::Member(&viewer_in), sale)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(seen["state"], "completed");
    assert_eq!(seen["tender"]["change_minor"], 500);
    let own = db::read_sale(&pool, SaleReader::Terminal(&cashier), sale)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(own["sale_id"], sale.to_string());

    let cashier_in = signed_in(&pool, &cashier_user, shop.org).await;
    assert!(matches!(
        db::read_sale(&pool, SaleReader::Member(&cashier_in), sale).await,
        Err(CommandError::Refused("not_permitted"))
    ));
    // Another cashier's terminal sees only its own till session's sales.
    let other = member(shop.org, 21, "cashier").await;
    let other_till = testing::seed_till(&options().await, shop.org).await;
    let elsewhere = at_till(&pool, &other, shop.org, other_till).await;
    assert!(
        db::read_sale(&pool, SaleReader::Terminal(&elsewhere), sale)
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn p15_a_racing_tender_and_void_have_exactly_one_winner() {
    let pool = pool().await;
    let owner = user(22).await;
    let shop = shop(&owner).await;
    let cashier = at_till(&pool, &owner, shop.org, shop.till).await;
    open_till(&pool, &cashier, 0).await;
    for _ in 0..5 {
        let sale = Uuid::now_v7();
        succeeded(create(&pool, &cashier, sale, &[line(shop.soda, 1)]).await);
        let (tendered, voided) = tokio::join!(
            tender(&pool, &cashier, key(), sale, (1_500, 1_500, 0)),
            void(&pool, &cashier, key(), sale, "race"),
        );
        let wins = [&tendered, &voided]
            .iter()
            .filter(|r| {
                matches!(
                    r,
                    Ok(Completed {
                        outcome: Outcome::Succeeded(_),
                        ..
                    })
                )
            })
            .count();
        assert_eq!(wins, 1, "{tendered:?} {voided:?}");
        let loser = if matches!(
            tendered,
            Ok(Completed {
                outcome: Outcome::Succeeded(_),
                ..
            })
        ) {
            refused(voided)
        } else {
            refused(tendered)
        };
        assert!(
            ["sale_not_open", "sale_has_tender"].contains(&loser.as_str()),
            "{loser}"
        );
    }
}

/// G0's idempotent-submission criterion under concurrency: a terminal that
/// retries before its first request has answered gets one sale, one tender
/// and one receipt, and both requests the same answer.
#[tokio::test]
async fn pos07_concurrent_submissions_of_one_sale_record_it_once() {
    let pool = pool().await;
    let owner = user(23).await;
    let shop = shop(&owner).await;
    let cashier = at_till(&pool, &owner, shop.org, shop.till).await;
    open_till(&pool, &cashier, 0).await;
    let rows = async |sql: &'static str, sale: Uuid| -> i64 {
        sqlx::query_scalar(sql)
            .bind(sale)
            .fetch_one(&mut superuser().await)
            .await
            .unwrap()
    };

    for _ in 0..5 {
        let sale = Uuid::now_v7();
        let lines = [line(shop.soda, 2)];
        let (first, second) = tokio::join!(
            create(&pool, &cashier, sale, &lines),
            create(&pool, &cashier, sale, &lines),
        );
        let (first, second) = (first.unwrap(), second.unwrap());
        assert_eq!(first.outcome, second.outcome);
        assert_ne!(first.replayed, second.replayed, "one ran, one replayed");
        assert_eq!(
            rows("SELECT count(*) FROM retail.pos_sales WHERE id = $1", sale).await,
            1
        );

        let key = key();
        let (first, second) = tokio::join!(
            tender(&pool, &cashier, key, sale, (3_000, 5_000, 2_000)),
            tender(&pool, &cashier, key, sale, (3_000, 5_000, 2_000)),
        );
        let (first, second) = (first.unwrap(), second.unwrap());
        assert_eq!(first.outcome, second.outcome);
        assert!(matches!(first.outcome, Outcome::Succeeded(_)), "{first:?}");
        assert_eq!(
            rows(
                "SELECT count(*) FROM retail.tenders WHERE sale_id = $1",
                sale
            )
            .await,
            1
        );
        assert_eq!(
            rows(
                "SELECT count(*) FROM retail.receipts WHERE sale_id = $1",
                sale
            )
            .await,
            1
        );
    }

    // The same id with different lines at the same moment: one sale, and
    // the other request is refused, whichever arrives first.
    let sale = Uuid::now_v7();
    let (few, many) = ([line(shop.soda, 1)], [line(shop.soda, 3)]);
    let (one, two) = tokio::join!(
        create(&pool, &cashier, sale, &few),
        create(&pool, &cashier, sale, &many),
    );
    let conflicts = [&one, &two]
        .iter()
        .filter(|r| matches!(r, Err(CommandError::IdempotencyConflict)))
        .count();
    assert_eq!(conflicts, 1, "{one:?} {two:?}");
    assert_eq!(
        rows("SELECT count(*) FROM retail.pos_sales WHERE id = $1", sale).await,
        1
    );
}

/// The cash a till session should hold, which a cashier isn't shown.
async fn expected_cash_of(session: Uuid) -> i64 {
    sqlx::query_scalar(
        "SELECT sum(CASE WHEN kind IN ('change_out', 'refund_out', 'abandon_out') \
                         THEN -amount_minor ELSE amount_minor END)::bigint \
         FROM retail.cash_movements WHERE till_session_id = $1",
    )
    .bind(session)
    .fetch_one(&mut superuser().await)
    .await
    .unwrap()
}
