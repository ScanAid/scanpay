//! A shop that sells, returns and refunds, for the tests that read what it
//! left behind. Each test binary has its own database,
//! `scanpay_retail_<test>_test`.

// Each test binary uses its own part of this module.
#![allow(dead_code)]

use scanpay_retail::{
    consumers,
    db::{self, OfflineLine, OfflineSale, SaleLineRequest},
    domain::{
        refund::ReturnLine, report::ReportPeriod, sale::ClientFigures, till_session::cash_amount,
    },
};
use scanpay_tx::{
    Cashier, CommandError, Completed, OutboxEvent, Outcome, SignedIn, authenticate,
    authenticate_cashier,
    testing::{self, SeededUser},
};
use scanpay_types::{IdempotencyKey, Money, OrganizationId};
use serde_json::{Value, json};
use sqlx::{Connection, PgConnection, PgPool, postgres::PgConnectOptions};
use tokio::sync::OnceCell;
use uuid::Uuid;

static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

pub async fn options() -> PgConnectOptions {
    PREPARED
        .get_or_init(|| {
            testing::database(concat!(
                "scanpay_retail_",
                env!("CARGO_CRATE_NAME"),
                "_test"
            ))
        })
        .await
        .clone()
}

pub async fn superuser() -> PgConnection {
    PgConnection::connect_with(&options().await).await.unwrap()
}

pub async fn pool() -> PgPool {
    testing::app_pool(&options().await, 4).await
}

pub async fn user(n: u32) -> SeededUser {
    testing::seed_user(&options().await, n).await
}

pub async fn member(org: OrganizationId, n: u32, role: &str) -> SeededUser {
    let seeded = user(n).await;
    testing::seed_member(&options().await, org, seeded.user_id, role, "active").await;
    seeded
}

pub async fn signed_in(pool: &PgPool, who: &SeededUser, org: OrganizationId) -> SignedIn {
    let token = testing::seed_bound_session(&options().await, who, org).await;
    authenticate(pool, &token).await.unwrap().unwrap()
}

pub async fn at_till(pool: &PgPool, who: &SeededUser, org: OrganizationId, till: Uuid) -> Cashier {
    let options = options().await;
    let device = testing::seed_device(&options, org, till, Uuid::now_v7().as_bytes()).await;
    let seeded = testing::seed_cashier_session(&options, who, org, device).await;
    authenticate_cashier(pool, &seeded.token)
        .await
        .unwrap()
        .unwrap()
}

pub fn key() -> IdempotencyKey {
    Uuid::now_v7().to_string().parse().unwrap()
}

/// A fresh key for `who`'s command `action`, with their step-up on it, as the
/// app asks for before a decision on the member's own phone.
pub async fn confirmed(who: &SignedIn, action: &str) -> IdempotencyKey {
    let key = key();
    testing::seed_step_up(&options().await, who, action, key).await;
    key
}

pub fn k(ngwee: i64) -> Money {
    cash_amount(ngwee, "ZMW").unwrap()
}

pub fn succeeded(result: Result<Completed, CommandError>) -> Value {
    match result.map(|c| c.outcome) {
        Ok(Outcome::Succeeded(value)) => value,
        other => panic!("expected success, got {other:?}"),
    }
}

pub fn refused(result: Result<Completed, CommandError>) -> String {
    match result.map(|c| c.outcome) {
        Ok(Outcome::Refused(code)) => code,
        Err(CommandError::Refused(code)) => code.to_owned(),
        other => panic!("expected a refusal, got {other:?}"),
    }
}

pub fn uuid(value: &Value, field: &str) -> Uuid {
    value[field].as_str().unwrap().parse().unwrap()
}

pub async fn product(org: OrganizationId, name: &str, price: i64) -> Uuid {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO retail.products (id, organization_id, name, active, unit_price_minor, \
           currency, created_by_user_id, created_at, updated_at, version) \
         VALUES ($1, $2, $3, true, $4, 'ZMW', $1, clock_timestamp(), clock_timestamp(), 1)",
    )
    .bind(id)
    .bind(org.as_uuid())
    .bind(name)
    .bind(price)
    .execute(&mut superuser().await)
    .await
    .unwrap();
    id
}

/// A shop with an owner, a manager and a cashier at a till with an open
/// session (float K100), a K15 soda and a K25 bread.
pub struct Shop {
    pub org: OrganizationId,
    pub till_session: Uuid,
    pub owner_user: SeededUser,
    pub owner: SignedIn,
    pub manager: SeededUser,
    pub manager_in: SignedIn,
    pub cashier_user: SeededUser,
    pub cashier: Cashier,
    pub soda: Uuid,
    pub bread: Uuid,
}

pub async fn shop(n: u32) -> Shop {
    let pool = pool().await;
    let options = options().await;
    let owner_user = user(n).await;
    let org = testing::seed_organization(&options, owner_user.user_id, "active").await;
    let till = testing::seed_till(&options, org).await;
    let manager = member(org, n + 1, "manager").await;
    let cashier_user = member(org, n + 2, "cashier").await;
    let cashier = at_till(&pool, &cashier_user, org, till).await;
    let opened =
        succeeded(db::open_till_session(&pool, &cashier, key(), "req", till, k(10_000)).await);
    Shop {
        org,
        till_session: uuid(&opened, "till_session_id"),
        owner: signed_in(&pool, &owner_user, org).await,
        owner_user,
        manager_in: signed_in(&pool, &manager, org).await,
        manager,
        soda: product(org, "Soda", 1_500).await,
        bread: product(org, "Bread", 2_500).await,
        cashier_user,
        cashier,
    }
}

/// Sells `lines` (product, quantity) for `total` ngwee, paid exactly.
pub async fn sell(shop: &Shop, lines: &[(Uuid, u32)], total: i64) -> Uuid {
    let pool = pool().await;
    let sale = Uuid::now_v7();
    let lines: Vec<_> = lines
        .iter()
        .map(|&(product_id, quantity)| SaleLineRequest {
            product_id,
            quantity,
        })
        .collect();
    succeeded(db::create_sale(&pool, &shop.cashier, "req", sale, &lines).await);
    let figures = ClientFigures {
        payable: k(total),
        cash_received: k(total),
        change: k(0),
    };
    succeeded(db::tender_sale(&pool, &shop.cashier, key(), "req", sale, figures).await);
    sale
}

/// Returns `quantity` of the sale's line 1, by the manager; nothing goes
/// back on the shelf.
pub async fn give_back(shop: &Shop, sale: Uuid, quantity: u32) -> Uuid {
    let line = ReturnLine {
        line_no: 1,
        quantity,
        restock: false,
    };
    return_lines(shop, sale, &[line]).await
}

/// Returns `lines` of the sale, by the manager.
pub async fn return_lines(shop: &Shop, sale: Uuid, lines: &[ReturnLine]) -> Uuid {
    let pool = pool().await;
    uuid(
        &succeeded(
            db::record_return(
                &pool,
                &shop.manager_in,
                key(),
                "req",
                sale,
                lines,
                "Damaged",
            )
            .await,
        ),
        "return_id",
    )
}

/// Refunds `amount` of a return: requested at the till, approved by the
/// manager through workflow's event, paid out at the till.
pub async fn refund(shop: &Shop, returned: Uuid, amount: i64) {
    let pool = pool().await;
    let requested = succeeded(
        db::request_cash_refund(&pool, &shop.cashier, key(), "req", returned, k(amount)).await,
    );
    let refund = uuid(&requested, "refund_id");
    let approval = Uuid::now_v7();
    let decided = OutboxEvent {
        event_id: Uuid::now_v7(),
        event_type: "approval.decided".to_owned(),
        event_version: 1,
        producer: "workflow".to_owned(),
        organization_id: Some(shop.org),
        aggregate_type: "approval_request".to_owned(),
        aggregate_id: approval,
        aggregate_version: 2,
        correlation_id: "req-decided".to_owned(),
        payload: json!({
            "approval_id": approval,
            "kind": "cash_refund",
            "subject_id": refund,
            "subject_ref": refund,
            "status": "approved",
            "decided_by_user_id": shop.manager.user_id,
        }),
        attempts: 0,
    };
    consumers::approval_decided(&pool, &decided).await.unwrap();
    succeeded(db::execute_cash_refund(&pool, &shop.cashier, key(), "req", refund).await);
}

/// Moves a sale's completion to `at`, behind the triggers.
pub async fn completed_at(sale: Uuid, at: &str) {
    let mut conn = superuser().await;
    sqlx::query("SET session_replication_role = replica")
        .execute(&mut conn)
        .await
        .unwrap();
    sqlx::query("UPDATE retail.pos_sales SET completed_at = $2::timestamptz WHERE id = $1")
        .bind(sale)
        .bind(at)
        .execute(&mut conn)
        .await
        .unwrap();
}

/// Everything the tests do today, whichever side of midnight they run.
pub async fn recent() -> ReportPeriod {
    let (from, to): (String, String) = sqlx::query_as(
        "SELECT (at - 1)::text, (at + 1)::text \
         FROM (SELECT (clock_timestamp() AT TIME ZONE 'Africa/Lusaka')::date AS at) d",
    )
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    ReportPeriod::parse(&from, &to).unwrap()
}

/// A second branch of the shop's organization, with a till in it and a cashier
/// selling there on a session opened after the till was placed.
pub async fn second_branch(shop: &Shop, n: u32) -> (Uuid, Uuid, Shop2) {
    let pool = pool().await;
    let options = options().await;
    let branch = Uuid::now_v7();
    let mut conn = superuser().await;
    sqlx::query(
        "INSERT INTO shared.branches \
         (id, organization_id, code, name, status, is_default, created_by_user_id, created_at, \
          version) \
         VALUES ($1, $2, 'B02', 'Second', 'active', false, $2, clock_timestamp(), 1)",
    )
    .bind(branch)
    .bind(shop.org.as_uuid())
    .execute(&mut conn)
    .await
    .unwrap();
    let till = testing::seed_till(&options, shop.org).await;
    sqlx::query("UPDATE retail.tills SET branch_ref = $1 WHERE id = $2")
        .bind(branch)
        .bind(till)
        .execute(&mut conn)
        .await
        .unwrap();
    let other = member(shop.org, n, "cashier").await;
    let cashier = at_till(&pool, &other, shop.org, till).await;
    let opened = succeeded(db::open_till_session(&pool, &cashier, key(), "req", till, k(0)).await);
    let default: Uuid = sqlx::query_scalar(
        "SELECT id FROM shared.branches WHERE organization_id = $1 AND is_default",
    )
    .bind(shop.org.as_uuid())
    .fetch_one(&mut conn)
    .await
    .unwrap();
    (
        default,
        branch,
        Shop2 {
            cashier,
            session: uuid(&opened, "till_session_id"),
        },
    )
}

pub struct Shop2 {
    pub cashier: Cashier,
    pub session: Uuid,
}

/// Sells at the second branch's till.
pub async fn sell_there(shop: &Shop, there: &Shop2, product: Uuid, total: i64) -> Uuid {
    let pool = pool().await;
    let sale = Uuid::now_v7();
    let lines = [SaleLineRequest {
        product_id: product,
        quantity: 1,
    }];
    succeeded(db::create_sale(&pool, &there.cashier, "req", sale, &lines).await);
    let figures = scanpay_retail::domain::sale::ClientFigures {
        payable: k(total),
        cash_received: k(total),
        change: k(0),
    };
    succeeded(db::tender_sale(&pool, &there.cashier, key(), "req", sale, figures).await);
    let _ = shop;
    sale
}

// Offline sales (Phase 3): shared by the sync and review-queue tests.
pub const HOUR_MS: i64 = 60 * 60 * 1000;

pub async fn now_ms() -> i64 {
    sqlx::query_scalar("SELECT (extract(epoch FROM clock_timestamp()) * 1000)::bigint")
        .fetch_one(&mut superuser().await)
        .await
        .unwrap()
}

/// A UUID v7 made at `ms` Unix milliseconds.
pub fn id_at(ms: i64) -> Uuid {
    let ts = u128::try_from(ms).unwrap();
    Uuid::from_u128((ts << 80) | (0x7u128 << 76) | (0x2u128 << 62) | u128::from(rand_bits()))
}

pub fn rand_bits() -> u64 {
    Uuid::now_v7().as_u128() as u64 & 0x3fff_ffff_ffff_ffff
}

pub async fn shop_address(org: OrganizationId, address: &str) {
    let mut conn = superuser().await;
    sqlx::query("UPDATE shared.organizations SET tpin = '1002003004' WHERE id = $1")
        .bind(org.as_uuid())
        .execute(&mut conn)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE shared.branches SET phone = '+260211234567', address = $2 \
         WHERE organization_id = $1",
    )
    .bind(org.as_uuid())
    .bind(address)
    .execute(&mut conn)
    .await
    .unwrap();
}

pub async fn till_code(org: OrganizationId) -> String {
    sqlx::query_scalar("SELECT code FROM retail.tills WHERE organization_id = $1")
        .bind(org.as_uuid())
        .fetch_one(&mut superuser().await)
        .await
        .unwrap()
}

/// Two sodas at K15, paid exactly, made `ago_ms` ago on the device.
pub async fn two_sodas(shop: &Shop, ago_ms: i64, counter: u32) -> OfflineSale {
    let made = now_ms().await - ago_ms;
    OfflineSale {
        sale_id: id_at(made),
        lines: vec![OfflineLine {
            product_id: shop.soda,
            quantity: 2,
            unit_price_minor: 1_500,
        }],
        made_at_ms: made,
        provisional_ref: format!("P-{}-{counter:06}", till_code(shop.org).await),
        figures: ClientFigures {
            payable: k(3_000),
            cash_received: k(5_000),
            change: k(2_000),
        },
        till_session_id: None,
    }
}

/// Moves every open till session of `org` back 100 hours, so a sale a device
/// made in that time was made during it.
pub async fn backdate_open_sessions(org: OrganizationId) {
    // The session's own trigger refuses any update that is not a transition,
    // so this connection skips triggers.
    let mut admin = superuser().await;
    sqlx::query("SET session_replication_role = replica")
        .execute(&mut admin)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE retail.till_sessions SET opened_at = opened_at - interval '100 hours' \
         WHERE organization_id = $1 AND state = 'open'",
    )
    .bind(org.as_uuid())
    .execute(&mut admin)
    .await
    .unwrap();
}

/// A shop whose till session has been open for 100 hours, so the offline
/// sales the tests make "an hour ago" were made during it.
pub async fn offline_shop(n: u32) -> Shop {
    let shop = shop(n).await;
    backdate_open_sessions(shop.org).await;
    shop
}

pub async fn sync(shop: &Shop, sale: &OfflineSale) -> Result<scanpay_tx::Completed, CommandError> {
    db::sync_sale(&pool().await, &shop.cashier, "req-sync", sale).await
}

pub async fn count(table: &str, org: OrganizationId) -> i64 {
    let sql = match table {
        "pos_sales" => "SELECT count(*) FROM retail.pos_sales WHERE organization_id = $1",
        "products" => "SELECT count(*) FROM retail.products WHERE organization_id = $1",
        "receipts" => "SELECT count(*) FROM retail.receipts WHERE organization_id = $1",
        "tenders" => "SELECT count(*) FROM retail.tenders WHERE organization_id = $1",
        "offline_sales" => "SELECT count(*) FROM retail.offline_sales WHERE organization_id = $1",
        "held_sales" => "SELECT count(*) FROM retail.held_sales WHERE organization_id = $1",
        "stock_skips" => "SELECT count(*) FROM retail.stock_skips WHERE organization_id = $1",
        other => panic!("no count for {other}"),
    };
    sqlx::query_scalar(sql)
        .bind(org.as_uuid())
        .fetch_one(&mut superuser().await)
        .await
        .unwrap()
}

/// A product's tracked level.
pub async fn on_hand(org: OrganizationId, product: Uuid) -> i64 {
    sqlx::query_scalar(
        "SELECT on_hand FROM retail.stock_levels WHERE organization_id = $1 AND product_id = $2",
    )
    .bind(org.as_uuid())
    .bind(product)
    .fetch_one(&mut superuser().await)
    .await
    .unwrap()
}
