//! Reports (Phase 2; POS-17) against real PostgreSQL with the real roles: a
//! completed sale, a return and a paid-out refund each reach the daily
//! totals through the event their command published, once however often it
//! is delivered, on their own Africa/Lusaka day; the sales, products and
//! cashiers reports read only those totals (`sale.read`).
//!
//! Needs `SCANPAY_TEST_ADMIN_URL`. Uses `scanpay_retail_reports_test`. Each
//! test seeds its own users, organization, till, products and devices.

use scanpay_retail::{
    consumers,
    db::{self, SaleLineRequest},
    domain::{
        refund::ReturnLine, report::ReportPeriod, sale::ClientFigures, till_session::cash_amount,
    },
};
use scanpay_tx::{
    Cashier, CommandError, Completed, ConsumeError, OutboxEvent, Outcome, SignedIn, authenticate,
    authenticate_cashier,
    testing::{self, SeededUser},
};
use scanpay_types::{IdempotencyKey, Money, OrganizationId};
use serde_json::{Value, json};
use sqlx::{Connection, PgConnection, PgPool, postgres::PgConnectOptions};
use tokio::sync::OnceCell;
use uuid::Uuid;

static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

async fn options() -> PgConnectOptions {
    PREPARED
        .get_or_init(|| testing::database("scanpay_retail_reports_test"))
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

async fn signed_in(pool: &PgPool, who: &SeededUser, org: OrganizationId) -> SignedIn {
    let token = testing::seed_bound_session(&options().await, who, org).await;
    authenticate(pool, &token).await.unwrap().unwrap()
}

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

fn succeeded(result: Result<Completed, CommandError>) -> Value {
    match result.map(|c| c.outcome) {
        Ok(Outcome::Succeeded(value)) => value,
        other => panic!("expected success, got {other:?}"),
    }
}

fn uuid(value: &Value, field: &str) -> Uuid {
    value[field].as_str().unwrap().parse().unwrap()
}

async fn product(org: OrganizationId, name: &str, price: i64) -> Uuid {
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
struct Shop {
    org: OrganizationId,
    owner_user: SeededUser,
    owner: SignedIn,
    manager: SeededUser,
    manager_in: SignedIn,
    cashier_user: SeededUser,
    cashier: Cashier,
    soda: Uuid,
    bread: Uuid,
}

async fn shop(n: u32) -> Shop {
    let pool = pool().await;
    let options = options().await;
    let owner_user = user(n).await;
    let org = testing::seed_organization(&options, owner_user.user_id, "active").await;
    let till = testing::seed_till(&options, org).await;
    let manager = member(org, n + 1, "manager").await;
    let cashier_user = member(org, n + 2, "cashier").await;
    let cashier = at_till(&pool, &cashier_user, org, till).await;
    succeeded(db::open_till_session(&pool, &cashier, key(), "req", till, k(10_000)).await);
    Shop {
        org,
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
async fn sell(shop: &Shop, lines: &[(Uuid, u32)], total: i64) -> Uuid {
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

/// Returns `quantity` of the sale's line 1, by the manager.
async fn give_back(shop: &Shop, sale: Uuid, quantity: u32) -> Uuid {
    let lines = [ReturnLine {
        line_no: 1,
        quantity,
    }];
    let pool = pool().await;
    uuid(
        &succeeded(
            db::record_return(
                &pool,
                &shop.manager_in,
                key(),
                "req",
                sale,
                &lines,
                "Damaged",
            )
            .await,
        ),
        "return_id",
    )
}

/// Refunds `amount` of a return: requested at the till, approved by the
/// manager through workflow's event, paid out at the till.
async fn refund(shop: &Shop, returned: Uuid, amount: i64) {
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

/// The organization's own report events as the commands published them.
async fn published(org: OrganizationId) -> Vec<OutboxEvent> {
    type Row = (Uuid, String, i32, String, String, Uuid, i64, String, String);
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT event_id, event_type, event_version, producer, aggregate_type, aggregate_id, \
                aggregate_version, correlation_id, payload::text \
         FROM shared.outbox_events WHERE organization_id = $1 \
           AND event_type IN ('pos_sale.completed', 'return.authorized', 'cash_refund.executed') \
         ORDER BY occurred_at",
    )
    .bind(org.as_uuid())
    .fetch_all(&mut superuser().await)
    .await
    .unwrap();
    rows.into_iter()
        .map(|r| OutboxEvent {
            event_id: r.0,
            event_type: r.1,
            event_version: r.2,
            producer: r.3,
            organization_id: Some(org),
            aggregate_type: r.4,
            aggregate_id: r.5,
            aggregate_version: r.6,
            correlation_id: r.7,
            payload: serde_json::from_str(&r.8).unwrap(),
            attempts: 0,
        })
        .collect()
}

/// Delivers them as the worker would, twice each.
async fn deliver(org: OrganizationId) {
    let pool = testing::worker_pool(&options().await, 2).await;
    for event in published(org).await {
        for _ in 0..2 {
            consumers::count_in_reports(&pool, &event).await.unwrap();
        }
    }
}

/// Moves a sale's completion to `at`, behind the triggers.
async fn completed_at(sale: Uuid, at: &str) {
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
async fn recent() -> ReportPeriod {
    let (from, to): (String, String) = sqlx::query_as(
        "SELECT (at - 1)::text, (at + 1)::text \
         FROM (SELECT (clock_timestamp() AT TIME ZONE 'Africa/Lusaka')::date AS at) d",
    )
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    ReportPeriod::parse(&from, &to).unwrap()
}

fn sum(rows: &[Value], field: &str) -> i64 {
    rows.iter().map(|r| r[field].as_i64().unwrap()).sum()
}

#[tokio::test]
async fn pos17_a_completed_sale_publishes_its_event_and_an_open_or_voided_one_does_not() {
    let pool = pool().await;
    let shop = shop(10).await;
    let sale = sell(&shop, &[(shop.soda, 2)], 3_000).await;
    let voided = Uuid::now_v7();
    let line = [SaleLineRequest {
        product_id: shop.soda,
        quantity: 1,
    }];
    succeeded(db::create_sale(&pool, &shop.cashier, "req", voided, &line).await);
    succeeded(db::void_sale(&pool, &shop.cashier, key(), "req", voided, "customer left").await);

    let events = published(shop.org).await;
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0].event_type, "pos_sale.completed");
    assert_eq!(
        (events[0].event_version, events[0].aggregate_version),
        (1, 2)
    );
    assert_eq!(events[0].aggregate_id, sale);
    assert_eq!(
        events[0].payload,
        json!({ "sale_id": sale, "currency": "ZMW", "amount_minor": 3_000 })
    );
}

#[tokio::test]
async fn pos17_the_sales_report_adds_up_sales_returns_and_refunds_once_each() {
    let pool = pool().await;
    let shop = shop(20).await;
    let sale = sell(&shop, &[(shop.soda, 2), (shop.bread, 1)], 5_500).await;
    sell(&shop, &[(shop.soda, 1)], 1_500).await;
    let returned = give_back(&shop, sale, 1).await;
    refund(&shop, returned, 1_000).await;

    let period = recent().await;
    assert!(
        db::sales_report(&pool, &shop.owner, period)
            .await
            .unwrap()
            .is_empty(),
        "nothing until the worker delivers the events"
    );
    deliver(shop.org).await;
    let days = db::sales_report(&pool, &shop.owner, period).await.unwrap();
    for (field, expected) in [
        ("sales_count", 2),
        ("sales_minor", 7_000),
        ("returns_count", 1),
        ("returns_minor", 1_500),
        ("net_sales_minor", 5_500),
        ("refunds_count", 1),
        ("refunds_minor", 1_000),
    ] {
        assert_eq!(sum(&days, field), expected, "{field}: {days:?}");
    }
    assert_eq!(days[0]["currency"], "ZMW");
}

#[tokio::test]
async fn pos17_a_sale_counts_on_its_lusaka_day_and_a_period_includes_both_ends() {
    let pool = pool().await;
    let shop = shop(30).await;
    for (at, price) in [
        ("2026-03-09 21:59:59+00", 1), // 23:59:59 on the 9th in Lusaka
        ("2026-03-09 22:00:00+00", 2), // midnight: the 10th
        ("2026-03-11 21:59:59+00", 1), // the 11th
    ] {
        let sale = sell(&shop, &[(shop.soda, price)], 1_500 * i64::from(price)).await;
        completed_at(sale, at).await;
    }
    deliver(shop.org).await;
    let report = async |from: &str, to: &str| -> Vec<(String, i64)> {
        let period = ReportPeriod::parse(from, to).unwrap();
        db::sales_report(&pool, &shop.owner, period)
            .await
            .unwrap()
            .iter()
            .map(|d| {
                (
                    d["date"].as_str().unwrap().to_owned(),
                    d["sales_minor"].as_i64().unwrap(),
                )
            })
            .collect()
    };
    let (ninth, tenth, eleventh) = (
        ("2026-03-09".to_owned(), 1_500),
        ("2026-03-10".to_owned(), 3_000),
        ("2026-03-11".to_owned(), 1_500),
    );
    assert_eq!(
        report("2026-03-01", "2026-03-31").await,
        [ninth, tenth.clone(), eleventh.clone()],
        "oldest first; days with nothing are left out"
    );
    assert_eq!(
        report("2026-03-10", "2026-03-11").await,
        [tenth.clone(), eleventh]
    );
    assert_eq!(report("2026-03-10", "2026-03-10").await, [tenth]);
}

#[tokio::test]
async fn pos17_the_products_report_ranks_products_and_pages() {
    let pool = pool().await;
    let shop = shop(40).await;
    // Two lines of one product add up; soda K45 less one returned, bread K50.
    let sale = sell(
        &shop,
        &[(shop.soda, 2), (shop.soda, 1), (shop.bread, 2)],
        9_500,
    )
    .await;
    give_back(&shop, sale, 1).await;
    deliver(shop.org).await;

    let period = recent().await;
    let page = async |after, limit| {
        db::products_report(&pool, &shop.owner, period, after, limit)
            .await
            .unwrap()
    };
    let all = page(None, 50).await;
    assert_eq!(
        all.rows,
        [
            json!({ "product_id": shop.bread, "name": "Bread", "currency": "ZMW",
                    "quantity_sold": 2, "sales_minor": 5_000, "quantity_returned": 0,
                    "returns_minor": 0, "net_sales_minor": 5_000 }),
            json!({ "product_id": shop.soda, "name": "Soda", "currency": "ZMW",
                    "quantity_sold": 3, "sales_minor": 4_500, "quantity_returned": 1,
                    "returns_minor": 1_500, "net_sales_minor": 3_000 }),
        ]
    );
    assert_eq!(all.next_cursor, None);

    let first = page(None, 1).await;
    assert_eq!(
        (&first.rows[..], first.next_cursor),
        (&all.rows[..1], Some(shop.bread))
    );
    let second = page(first.next_cursor, 1).await;
    assert_eq!(
        (&second.rows[..], second.next_cursor),
        (&all.rows[1..], None)
    );
    assert!(
        page(Some(Uuid::now_v7()), 50).await.rows.is_empty(),
        "unknown cursor"
    );
}

#[tokio::test]
async fn pos17_the_cashiers_report_credits_each_member_with_what_they_did() {
    let pool = pool().await;
    let shop = shop(50).await;
    let sale = sell(&shop, &[(shop.soda, 2)], 3_000).await;
    let returned = give_back(&shop, sale, 1).await;
    refund(&shop, returned, 1_500).await;
    deliver(shop.org).await;

    let period = recent().await;
    let all = db::cashiers_report(&pool, &shop.owner, period, None, 50)
        .await
        .unwrap();
    assert_eq!(
        all.rows,
        [
            json!({ "user_id": shop.cashier_user.user_id, "currency": "ZMW", "sales_count": 1,
                    "sales_minor": 3_000, "returns_count": 0, "returns_minor": 0,
                    "refunds_count": 1, "refunds_minor": 1_500 }),
            json!({ "user_id": shop.manager.user_id, "currency": "ZMW", "sales_count": 0,
                    "sales_minor": 0, "returns_count": 1, "returns_minor": 1_500,
                    "refunds_count": 0, "refunds_minor": 0 }),
        ]
    );
    let first = db::cashiers_report(&pool, &shop.owner, period, None, 1)
        .await
        .unwrap();
    assert_eq!(first.next_cursor, Some(shop.cashier_user.user_id));
    let second = db::cashiers_report(&pool, &shop.owner, period, first.next_cursor, 1)
        .await
        .unwrap();
    assert_eq!(
        (&second.rows[..], second.next_cursor),
        (&all.rows[1..], None)
    );
}

#[tokio::test]
async fn dec31_reports_need_sale_read_and_r08_show_only_ones_own_organization() {
    let pool = pool().await;
    let shop = shop(60).await;
    sell(&shop, &[(shop.soda, 1)], 1_500).await;
    deliver(shop.org).await;
    let period = recent().await;

    for (n, role) in [(63, "finance"), (64, "viewer")] {
        let who = member(shop.org, n, role).await;
        let who = signed_in(&pool, &who, shop.org).await;
        assert_eq!(
            db::sales_report(&pool, &who, period).await.unwrap().len(),
            1,
            "{role}"
        );
    }
    let cashier = signed_in(&pool, &shop.cashier_user, shop.org).await;
    let refused = |result: Result<(), CommandError>| {
        assert!(
            matches!(result, Err(CommandError::Refused("not_permitted"))),
            "{result:?}"
        );
    };
    refused(db::sales_report(&pool, &cashier, period).await.map(|_| ()));
    refused(
        db::products_report(&pool, &cashier, period, None, 50)
            .await
            .map(|_| ()),
    );
    refused(
        db::cashiers_report(&pool, &cashier, period, None, 50)
            .await
            .map(|_| ()),
    );

    // The same owner in another organization of theirs sees none of it.
    let other =
        testing::seed_organization(&options().await, shop.owner_user.user_id, "active").await;
    let elsewhere = signed_in(&pool, &shop.owner_user, other).await;
    assert!(
        db::sales_report(&pool, &elsewhere, period)
            .await
            .unwrap()
            .is_empty()
    );
    let products = db::products_report(&pool, &elsewhere, period, None, 50)
        .await
        .unwrap();
    let cashiers = db::cashiers_report(&pool, &elsewhere, period, None, 50)
        .await
        .unwrap();
    assert!(products.rows.is_empty() && cashiers.rows.is_empty());
}

#[tokio::test]
async fn pos17_an_event_that_names_no_completed_sale_is_never_counted_silently() {
    let shop = shop(70).await;
    let sale = sell(&shop, &[(shop.soda, 1)], 1_500).await;
    let mut event = published(shop.org).await.remove(0);
    let worker = testing::worker_pool(&options().await, 2).await;

    event.payload = json!({ "currency": "ZMW" });
    assert_eq!(
        consumers::count_in_reports(&worker, &event).await,
        Err(ConsumeError::Malformed)
    );
    event.payload = json!({ "sale_id": Uuid::now_v7() });
    assert!(
        matches!(
            consumers::count_in_reports(&worker, &event).await,
            Err(ConsumeError::Retryable(_))
        ),
        "retried, then dead-lettered with an alert"
    );
    // The failure stored nothing, so the real event still counts.
    event.payload = json!({ "sale_id": sale });
    consumers::count_in_reports(&worker, &event).await.unwrap();
}
