//! Returns and cash refunds (Phase 2; POS-14, POS-15; decided by Mwapsam
//! 19 Dec 2026) against real PostgreSQL with the real roles: recording a
//! return (`return.authorize`), requesting a refund at a till
//! (`refund.request`), workflow's decision reaching retail through
//! `approval.decided`, and paying the refund out into an open till session
//! (`till.operate`, the session's opener), which cash-up then subtracts.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL`. Uses `scanpay_retail_refunds_test`. Each
//! test seeds its own users, organization, till, products and devices.

use scanpay_retail::{
    consumers,
    db::{self, SaleLineRequest, SaleReader},
    domain::{refund::ReturnLine, sale::ClientFigures, till_session::cash_amount},
};
use scanpay_tx::{
    Cashier, CommandError, Completed, OutboxEvent, Outcome, SignedIn, Terminal, authenticate,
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
        .get_or_init(|| testing::database("scanpay_retail_refunds_test"))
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

fn refused(result: Result<Completed, CommandError>) -> String {
    match result.map(|c| c.outcome) {
        Ok(Outcome::Refused(code)) => code,
        Err(CommandError::Refused(code)) => code.to_owned(),
        other => panic!("expected a refusal, got {other:?}"),
    }
}

fn uuid(value: &Value, field: &str) -> Uuid {
    value[field].as_str().unwrap().parse().unwrap()
}

/// A shop: its owner signed in, a manager signed in, a cashier at the till
/// with an open session (float K100), and one completed sale of two sodas
/// (K15 each) and a bread (K25), K55 in all.
struct Shop {
    org: OrganizationId,
    till: Uuid,
    owner: SignedIn,
    manager: SeededUser,
    manager_in: SignedIn,
    cashier_user: SeededUser,
    cashier: Cashier,
    session: Uuid,
    sale: Uuid,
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
    let soda = product(org, "Soda", 1_500).await;
    let bread = product(org, "Bread", 2_500).await;
    let session = uuid(
        &succeeded(db::open_till_session(&pool, &cashier, key(), "req", till, k(10_000)).await),
        "till_session_id",
    );
    let sale = Uuid::now_v7();
    let lines = [
        SaleLineRequest {
            product_id: soda,
            quantity: 2,
        },
        SaleLineRequest {
            product_id: bread,
            quantity: 1,
        },
    ];
    succeeded(db::create_sale(&pool, &cashier, "req", sale, &lines).await);
    succeeded(
        db::tender_sale(
            &pool,
            &cashier,
            key(),
            "req",
            sale,
            ClientFigures {
                payable: k(5_500),
                cash_received: k(5_500),
                change: k(0),
            },
        )
        .await,
    );
    Shop {
        org,
        till,
        owner: signed_in(&pool, &owner_user, org).await,
        manager_in: signed_in(&pool, &manager, org).await,
        manager,
        cashier_user,
        cashier,
        session,
        sale,
    }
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

fn line(line_no: u16, quantity: u32) -> ReturnLine {
    ReturnLine {
        line_no,
        quantity,
        restock: false,
    }
}

async fn record(
    pool: &PgPool,
    who: &SignedIn,
    key: IdempotencyKey,
    sale: Uuid,
    lines: &[ReturnLine],
) -> Result<Completed, CommandError> {
    db::record_return(pool, who, key, "req-return", sale, lines, "Damaged").await
}

async fn request(
    pool: &PgPool,
    cashier: &Cashier,
    key: IdempotencyKey,
    ret: Uuid,
    amount: i64,
) -> Result<Completed, CommandError> {
    db::request_cash_refund(pool, cashier, key, "req-refund", ret, k(amount)).await
}

/// workflow's `approval.decided` for refund `refund`, as the worker would
/// deliver it to retail.
async fn decided(pool: &PgPool, org: OrganizationId, refund: Uuid, status: &str, approver: Uuid) {
    let approval = Uuid::now_v7();
    let event = OutboxEvent {
        event_id: Uuid::now_v7(),
        event_type: "approval.decided".to_owned(),
        event_version: 1,
        producer: "workflow".to_owned(),
        organization_id: Some(org),
        aggregate_type: "approval_request".to_owned(),
        aggregate_id: approval,
        aggregate_version: 2,
        correlation_id: "req-decided".to_owned(),
        payload: json!({
            "approval_id": approval,
            "kind": "cash_refund",
            "subject_id": refund,
            "subject_ref": refund,
            "status": status,
            "decided_by_user_id": approver,
        }),
        attempts: 0,
    };
    consumers::approval_decided(pool, &event).await.unwrap();
    // A redelivery replays.
    consumers::approval_decided(pool, &event).await.unwrap();
}

async fn refund_state(pool: &PgPool, shop: &Shop, refund: Uuid) -> String {
    let read = db::read_cash_refund(pool, SaleReader::Member(&shop.owner), refund)
        .await
        .unwrap()
        .unwrap();
    read["state"].as_str().unwrap().to_owned()
}

#[tokio::test]
async fn pos14_a_manager_records_a_return_valued_at_the_prices_sold() {
    let pool = pool().await;
    let shop = shop(10).await;
    let return_key = key();
    let returned = succeeded(
        record(
            &pool,
            &shop.manager_in,
            return_key,
            shop.sale,
            &[line(1, 1), line(2, 1)],
        )
        .await,
    );
    assert_eq!(returned["sale_id"], shop.sale.to_string());
    assert_eq!(returned["amount_minor"], 4_000, "K15 + K25");
    assert_eq!(returned["currency"], "ZMW");
    assert_eq!(returned["reason"], "Damaged");
    assert_eq!(returned["lines"][0]["amount_minor"], 1_500);
    assert_eq!(
        returned["authorized_by_user_id"],
        shop.manager.user_id.to_string()
    );
    let replay = record(
        &pool,
        &shop.manager_in,
        return_key,
        shop.sale,
        &[line(1, 1), line(2, 1)],
    )
    .await
    .unwrap();
    assert!(replay.replayed);
    assert!(matches!(
        record(
            &pool,
            &shop.manager_in,
            return_key,
            shop.sale,
            &[line(1, 2)]
        )
        .await,
        Err(CommandError::IdempotencyConflict)
    ));

    // What's left: one soda, no bread.
    assert_eq!(
        refused(record(&pool, &shop.owner, key(), shop.sale, &[line(2, 1)]).await),
        "exceeds_returnable"
    );
    assert_eq!(
        refused(record(&pool, &shop.owner, key(), shop.sale, &[line(1, 2)]).await),
        "exceeds_returnable"
    );
    succeeded(record(&pool, &shop.owner, key(), shop.sale, &[line(1, 1)]).await);

    let read = db::read_return(
        &pool,
        SaleReader::Member(&shop.owner),
        uuid(&returned, "return_id"),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(read, returned);

    let (audited, refusals, untargeted, events): (i64, i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM shared.audit_records WHERE organization_id = $1 \
                   AND action = 'record_return' AND outcome = 'succeeded'), \
                (SELECT count(*) FROM shared.audit_records WHERE organization_id = $1 \
                   AND action = 'record_return' AND outcome = 'refused'), \
                (SELECT count(*) FROM shared.audit_records WHERE organization_id = $1 \
                   AND action = 'record_return' AND outcome = 'refused' \
                   AND target_id IS NULL), \
                (SELECT count(*) FROM shared.outbox_events WHERE organization_id = $1 \
                   AND event_type = 'return.authorized')",
    )
    .bind(shop.org.as_uuid())
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!((audited, events), (2, 2));
    assert_eq!(
        (refusals, untargeted),
        (2, 2),
        "both refusals are audited (05 TX-8), with no target: the return doesn't exist yet"
    );
}

#[tokio::test]
async fn pos14_returns_are_refused_for_bad_lines_unknown_sales_and_open_sales() {
    let pool = pool().await;
    let shop = shop(20).await;
    for (lines, code) in [
        (vec![], "empty_return"),
        (vec![line(1, 0)], "quantity_invalid"),
        (vec![line(1, 1), line(1, 1)], "duplicate_line"),
    ] {
        assert_eq!(
            refused(record(&pool, &shop.owner, key(), shop.sale, &lines).await),
            code
        );
    }
    assert_eq!(
        refused(
            db::record_return(
                &pool,
                &shop.owner,
                key(),
                "req",
                shop.sale,
                &[line(1, 1)],
                " "
            )
            .await
        ),
        "reason_required"
    );
    assert_eq!(
        refused(record(&pool, &shop.owner, key(), shop.sale, &[line(9, 1)]).await),
        "line_not_found"
    );
    assert_eq!(
        refused(record(&pool, &shop.owner, key(), Uuid::now_v7(), &[line(1, 1)]).await),
        "sale_not_found"
    );

    let open_sale = Uuid::now_v7();
    let soda: Uuid = sqlx::query_scalar(
        "SELECT id FROM retail.products WHERE organization_id = $1 AND name = 'Soda'",
    )
    .bind(shop.org.as_uuid())
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    succeeded(
        db::create_sale(
            &pool,
            &shop.cashier,
            "req",
            open_sale,
            &[SaleLineRequest {
                product_id: soda,
                quantity: 1,
            }],
        )
        .await,
    );
    assert_eq!(
        refused(record(&pool, &shop.owner, key(), open_sale, &[line(1, 1)]).await),
        "sale_not_completed"
    );
}

#[tokio::test]
async fn dec31_only_an_owner_or_manager_records_a_return_and_only_in_their_organization() {
    let pool = pool().await;
    let shop = shop(30).await;
    let cashier_in = signed_in(&pool, &shop.cashier_user, shop.org).await;
    assert_eq!(
        refused(record(&pool, &cashier_in, key(), shop.sale, &[line(1, 1)]).await),
        "not_permitted"
    );
    let other = shop_owner_elsewhere(&pool, 35).await;
    assert_eq!(
        refused(record(&pool, &other, key(), shop.sale, &[line(1, 1)]).await),
        "sale_not_found",
        "another organization's sale is unknown"
    );
}

async fn shop_owner_elsewhere(pool: &PgPool, n: u32) -> SignedIn {
    let options = options().await;
    let owner = user(n).await;
    let org = testing::seed_organization(&options, owner.user_id, "active").await;
    signed_in(pool, &owner, org).await
}

#[tokio::test]
async fn pos15_a_refund_is_requested_approved_then_paid_out_and_cash_up_subtracts_it() {
    let pool = pool().await;
    let shop = shop(40).await;
    let ret = uuid(
        &succeeded(record(&pool, &shop.manager_in, key(), shop.sale, &[line(1, 2)]).await),
        "return_id",
    );

    let refund_key = key();
    let requested = succeeded(request(&pool, &shop.cashier, refund_key, ret, 3_000).await);
    assert_eq!(requested["state"], "requested");
    assert_eq!(requested["amount_minor"], 3_000);
    assert_eq!(requested["return_id"], ret.to_string());
    let refund = uuid(&requested, "refund_id");
    assert!(
        request(&pool, &shop.cashier, refund_key, ret, 3_000)
            .await
            .unwrap()
            .replayed
    );
    assert_eq!(
        refused(request(&pool, &shop.cashier, key(), ret, 1).await),
        "exceeds_refundable",
        "the pending refund takes the whole return"
    );
    let event: (i64,) = sqlx::query_as(
        "SELECT count(*) FROM shared.outbox_events WHERE organization_id = $1 \
           AND event_type = 'cash_refund.requested' AND payload->>'refund_id' = $2",
    )
    .bind(shop.org.as_uuid())
    .bind(refund.to_string())
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(event.0, 1, "workflow is asked to approve it");

    assert_eq!(
        refused(db::execute_cash_refund(&pool, &shop.cashier, key(), "req", refund).await),
        "refund_not_authorized"
    );
    assert_eq!(
        refusal_audits(shop.org, refund).await,
        vec![(
            "execute_cash_refund".to_owned(),
            "refund_not_authorized".to_owned(),
            Some(shop.cashier.user_id()),
            Some(shop.cashier.device_id()),
        )],
        "the early payout is audited against the refund (05 TX-8)"
    );
    decided(&pool, shop.org, refund, "approved", shop.manager.user_id).await;
    assert_eq!(refund_state(&pool, &shop, refund).await, "authorized");

    let pay_key = key();
    let paid =
        succeeded(db::execute_cash_refund(&pool, &shop.cashier, pay_key, "req", refund).await);
    assert_eq!(paid["state"], "executed");
    assert_eq!(paid["till_session_id"], shop.session.to_string());
    assert!(
        db::execute_cash_refund(&pool, &shop.cashier, pay_key, "req", refund)
            .await
            .unwrap()
            .replayed
    );
    assert_eq!(
        refused(db::execute_cash_refund(&pool, &shop.cashier, key(), "req", refund).await),
        "refund_not_authorized",
        "paid out once"
    );

    // Expected cash: float + K55 sold − K30 refunded.
    let current = db::current_till_session(&pool, &shop.cashier)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        expected_cash_of(current.till_session_id).await,
        10_000 + 5_500 - 3_000
    );
    assert_eq!(
        (current.expected_cash_minor, current.cash_refunds_paid_minor),
        (None, 3_000),
        "a cashier sees what they paid back, not what to find"
    );
    let closed = succeeded(
        db::close_till_session(&pool, &shop.cashier, key(), "req", shop.session, k(12_500)).await,
    );
    assert_eq!(
        closed["state"], "closed",
        "the count matches with no variance"
    );

    let audited: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM shared.audit_records WHERE organization_id = $1 AND target_id = $2 \
         AND outcome = 'succeeded' \
         AND action IN ('request_cash_refund', 'record_refund_decision', 'execute_cash_refund')",
    )
    .bind(shop.org.as_uuid())
    .bind(refund)
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(audited, 3, "three separately audited steps");
    assert_eq!(
        refusal_audits(shop.org, refund).await.len(),
        2,
        "and both refused payouts, before approval and after the payout"
    );
}

/// The refusal audit records that target `target`: action, refusal code,
/// actor and device, oldest first.
async fn refusal_audits(
    org: OrganizationId,
    target: Uuid,
) -> Vec<(String, String, Option<Uuid>, Option<Uuid>)> {
    sqlx::query_as(
        "SELECT action, refusal_code, actor_ref, device_ref FROM shared.audit_records \
         WHERE organization_id = $1 AND target_id = $2 AND outcome = 'refused' \
         ORDER BY occurred_at",
    )
    .bind(org.as_uuid())
    .bind(target)
    .fetch_all(&mut superuser().await)
    .await
    .unwrap()
}

#[tokio::test]
async fn pos15_a_rejected_refund_is_never_paid_and_frees_its_amount() {
    let pool = pool().await;
    let shop = shop(50).await;
    let ret = uuid(
        &succeeded(record(&pool, &shop.owner, key(), shop.sale, &[line(2, 1)]).await),
        "return_id",
    );
    let refund = uuid(
        &succeeded(request(&pool, &shop.cashier, key(), ret, 2_500).await),
        "refund_id",
    );
    decided(&pool, shop.org, refund, "rejected", shop.manager.user_id).await;
    assert_eq!(refund_state(&pool, &shop, refund).await, "rejected");
    assert_eq!(
        refused(db::execute_cash_refund(&pool, &shop.cashier, key(), "req", refund).await),
        "refund_not_authorized"
    );
    succeeded(request(&pool, &shop.cashier, key(), ret, 2_500).await);
}

#[tokio::test]
async fn a_refund_is_paid_out_only_by_the_opener_of_an_open_session_on_the_till() {
    let pool = pool().await;
    let shop = shop(60).await;
    let ret = uuid(
        &succeeded(record(&pool, &shop.owner, key(), shop.sale, &[line(1, 1)]).await),
        "return_id",
    );
    let refund = uuid(
        &succeeded(request(&pool, &shop.cashier, key(), ret, 1_500).await),
        "refund_id",
    );
    decided(&pool, shop.org, refund, "approved", shop.manager.user_id).await;

    let manager_at_till = at_till(&pool, &shop.manager, shop.org, shop.till).await;
    assert_eq!(
        refused(db::execute_cash_refund(&pool, &manager_at_till, key(), "req", refund).await),
        "not_permitted",
        "not the session's opener"
    );

    let other_till = testing::seed_till(&options().await, shop.org).await;
    let elsewhere = at_till(&pool, &shop.cashier_user, shop.org, other_till).await;
    assert_eq!(
        refused(db::execute_cash_refund(&pool, &elsewhere, key(), "req", refund).await),
        "session_closed",
        "no open session on that till"
    );
    assert_eq!(
        refused(db::execute_cash_refund(&pool, &shop.cashier, key(), "req", Uuid::now_v7()).await),
        "refund_not_found"
    );
}

#[tokio::test]
async fn dec31_a_viewer_cannot_request_a_refund_and_refunds_stay_in_their_organization() {
    let pool = pool().await;
    let shop = shop(70).await;
    let ret = uuid(
        &succeeded(record(&pool, &shop.owner, key(), shop.sale, &[line(1, 1)]).await),
        "return_id",
    );
    let viewer = member(shop.org, 75, "viewer").await;
    let viewer_at_till = at_till(&pool, &viewer, shop.org, shop.till).await;
    assert_eq!(
        refused(request(&pool, &viewer_at_till, key(), ret, 1_500).await),
        "not_permitted"
    );

    let options = options().await;
    let other_owner = user(76).await;
    let other_org = testing::seed_organization(&options, other_owner.user_id, "active").await;
    let other_till = testing::seed_till(&options, other_org).await;
    let other_cashier = at_till(&pool, &other_owner, other_org, other_till).await;
    assert_eq!(
        refused(request(&pool, &other_cashier, key(), ret, 1_500).await),
        "return_not_found"
    );
    let other_in = signed_in(&pool, &other_owner, other_org).await;
    assert!(
        db::read_return(&pool, SaleReader::Member(&other_in), ret)
            .await
            .unwrap()
            .is_none()
    );
}

/// Closes the shop's first session with its exact cash, then opens a new one
/// at the same till with `float`: earlier sales' cash is no longer there.
async fn new_session(pool: &PgPool, shop: &Shop, float: i64) -> Uuid {
    succeeded(
        db::close_till_session(pool, &shop.cashier, key(), "req", shop.session, k(15_500)).await,
    );
    uuid(
        &succeeded(
            db::open_till_session(pool, &shop.cashier, key(), "req", shop.till, k(float)).await,
        ),
        "till_session_id",
    )
}

async fn refund_outs(session: Uuid) -> (i64, i64) {
    sqlx::query_as(
        "SELECT count(*), coalesce(sum(amount_minor), 0)::bigint FROM retail.cash_movements \
         WHERE till_session_id = $1 AND kind = 'refund_out'",
    )
    .bind(session)
    .fetch_one(&mut superuser().await)
    .await
    .unwrap()
}

async fn authorized_refund(pool: &PgPool, shop: &Shop, ret: Uuid, amount: i64) -> Uuid {
    let refund = uuid(
        &succeeded(request(pool, &shop.cashier, key(), ret, amount).await),
        "refund_id",
    );
    decided(pool, shop.org, refund, "approved", shop.manager.user_id).await;
    refund
}

/// Task 24: a refund paid today on
/// yesterday's sale is today's drawer's, and yesterday's count stays as it was.
#[tokio::test]
async fn pos15_a_refund_on_yesterdays_sale_counts_in_todays_session_only() {
    let pool = pool().await;
    let shop = shop(110).await;
    let today = new_session(&pool, &shop, 5_000).await;
    let mut admin = superuser().await;
    sqlx::query("SET session_replication_role = replica")
        .execute(&mut admin)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE retail.till_sessions SET opened_at = opened_at - interval '1 day', \
           closed_at = closed_at - interval '1 day' WHERE id = $1",
    )
    .bind(shop.session)
    .execute(&mut admin)
    .await
    .unwrap();
    let paid_back = async || {
        let current = db::current_till_session(&pool, &shop.cashier).await;
        let current = current.unwrap().unwrap();
        (current.till_session_id, current.cash_refunds_paid_minor)
    };
    assert_eq!(paid_back().await, (today, 0));

    let ret = record(&pool, &shop.manager_in, key(), shop.sale, &[line(1, 2)]).await;
    let ret = uuid(&succeeded(ret), "return_id");
    let refund = authorized_refund(&pool, &shop, ret, 3_000).await;
    let paid = db::execute_cash_refund(&pool, &shop.cashier, key(), "req", refund).await;
    assert_eq!(succeeded(paid)["till_session_id"], today.to_string());

    assert_eq!(paid_back().await, (today, 3_000));
    assert_eq!(refund_outs(today).await, (1, 3_000));
    assert_eq!(refund_outs(shop.session).await, (0, 0), "not yesterday's");
    assert_eq!(expected_cash_of(shop.session).await, 15_500);
    assert_eq!(expected_cash_of(today).await, 2_000);
}

/// What the sales list and the receipt say came back of the shop's sale:
/// the cash given back in each, then each line's returned quantity.
async fn shown(pool: &PgPool, shop: &Shop) -> (i64, i64, Vec<i64>) {
    let page = db::list_sales(
        pool,
        SaleReader::Terminal(&shop.cashier),
        db::SaleQuery {
            after: None,
            limit: 50,
            till_session_id: None,
            state: None,
            customer_id: None,
            provisional_reference: None,
            mine: false,
        },
    )
    .await
    .unwrap();
    let row = &page.sales[0];
    assert_eq!(row["sale_id"], shop.sale.to_string());
    let number = row["receipt_number"].as_str().unwrap();
    let receipt = db::read_receipt(pool, SaleReader::Terminal(&shop.cashier), number)
        .await
        .unwrap()
        .unwrap();
    let returned = receipt["lines"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| l["returned_quantity"].as_i64().expect("returned_quantity"))
        .collect();
    (
        row["refunded_minor"].as_i64().expect("in the list"),
        receipt["refunded_minor"].as_i64().expect("on the receipt"),
        returned,
    )
}

/// POS-14, POS-15: goods show as returned once the return is recorded; cash
/// shows as given back only once it is paid out (R4).
#[tokio::test]
async fn pos15_the_sales_list_and_receipt_show_what_came_back() {
    let pool = pool().await;
    let shop = shop(130).await;
    let pay = async |refund: Uuid| {
        succeeded(db::execute_cash_refund(&pool, &shop.cashier, key(), "req", refund).await)
    };
    assert_eq!(shown(&pool, &shop).await, (0, 0, vec![0, 0]));

    let soda = uuid(
        &succeeded(record(&pool, &shop.manager_in, key(), shop.sale, &[line(1, 1)]).await),
        "return_id",
    );
    assert_eq!(shown(&pool, &shop).await, (0, 0, vec![1, 0]));

    let turned_down = uuid(
        &succeeded(request(&pool, &shop.cashier, key(), soda, 1_500).await),
        "refund_id",
    );
    assert_eq!(shown(&pool, &shop).await, (0, 0, vec![1, 0]), "requested");
    decided(
        &pool,
        shop.org,
        turned_down,
        "rejected",
        shop.manager.user_id,
    )
    .await;
    assert_eq!(shown(&pool, &shop).await, (0, 0, vec![1, 0]), "rejected");

    let part = authorized_refund(&pool, &shop, soda, 1_000).await;
    assert_eq!(
        shown(&pool, &shop).await,
        (0, 0, vec![1, 0]),
        "approved is not paid"
    );
    pay(part).await;
    assert_eq!(shown(&pool, &shop).await, (1_000, 1_000, vec![1, 0]));

    // A second return, and the rest of the first: they add up.
    let rest = uuid(
        &succeeded(
            record(
                &pool,
                &shop.manager_in,
                key(),
                shop.sale,
                &[line(1, 1), line(2, 1)],
            )
            .await,
        ),
        "return_id",
    );
    assert_eq!(shown(&pool, &shop).await, (1_000, 1_000, vec![2, 1]));
    let last = authorized_refund(&pool, &shop, rest, 4_000).await;
    pay(last).await;
    let part = authorized_refund(&pool, &shop, soda, 500).await;
    pay(part).await;
    assert_eq!(shown(&pool, &shop).await, (5_500, 5_500, vec![2, 1]));
}

#[tokio::test]
async fn pos15_a_payout_is_refused_when_the_till_holds_too_little_cash() {
    let pool = pool().await;
    let shop = shop(80).await;
    // The bread (K25) comes back after the till was cashed up and reopened
    // with a K10 float.
    let session = new_session(&pool, &shop, 1_000).await;
    let ret = uuid(
        &succeeded(record(&pool, &shop.manager_in, key(), shop.sale, &[line(2, 1)]).await),
        "return_id",
    );
    let refund = authorized_refund(&pool, &shop, ret, 2_500).await;

    let pay_key = key();
    assert_eq!(
        refused(db::execute_cash_refund(&pool, &shop.cashier, pay_key, "req", refund).await),
        "insufficient_cash"
    );
    assert_eq!(
        refused(db::execute_cash_refund(&pool, &shop.cashier, pay_key, "req", refund).await),
        "insufficient_cash",
        "the same key replays the stored refusal"
    );
    assert_eq!(
        refusal_audits(shop.org, refund).await,
        vec![(
            "execute_cash_refund".to_owned(),
            "insufficient_cash".to_owned(),
            Some(shop.cashier.user_id()),
            Some(shop.cashier.device_id()),
        )],
        "audited once against the refund, not again on the replay"
    );
    assert_eq!(
        refund_state(&pool, &shop, refund).await,
        "authorized",
        "a refused payout leaves the refund unpaid"
    );
    assert_eq!(
        refund_outs(session).await,
        (0, 0),
        "and records no cash out"
    );
    let current = db::current_till_session(&pool, &shop.cashier)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(expected_cash_of(current.till_session_id).await, 1_000);
}

#[tokio::test]
async fn pos15_concurrent_payouts_never_spend_the_same_cash_twice() {
    let pool = pool().await;
    let shop = shop(90).await;
    // K20 in the till; two approved refunds of K15 each (one soda apiece).
    let session = new_session(&pool, &shop, 2_000).await;
    let ret = uuid(
        &succeeded(record(&pool, &shop.manager_in, key(), shop.sale, &[line(1, 2)]).await),
        "return_id",
    );
    let first = authorized_refund(&pool, &shop, ret, 1_500).await;
    let second = authorized_refund(&pool, &shop, ret, 1_500).await;

    let (a, b) = tokio::join!(
        db::execute_cash_refund(&pool, &shop.cashier, key(), "req-a", first),
        db::execute_cash_refund(&pool, &shop.cashier, key(), "req-b", second),
    );
    let outcomes = [a.map(|c| c.outcome), b.map(|c| c.outcome)];
    let paid = outcomes
        .iter()
        .filter(|o| matches!(o, Ok(Outcome::Succeeded(_))))
        .count();
    let short = outcomes
        .iter()
        .filter(|o| matches!(o, Ok(Outcome::Refused(code)) if code.as_str() == "insufficient_cash"))
        .count();
    assert_eq!((paid, short), (1, 1), "{outcomes:?}");
    assert_eq!(refund_outs(session).await, (1, 1_500), "exactly one payout");
    let current = db::current_till_session(&pool, &shop.cashier)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        expected_cash_of(current.till_session_id).await,
        500,
        "never below zero"
    );
}

/// Audit records of `action` in `org` with `outcome`.
async fn audits(org: OrganizationId, action: &str, outcome: &str) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM shared.audit_records \
         WHERE organization_id = $1 AND action = $2 AND outcome = $3",
    )
    .bind(org.as_uuid())
    .bind(action)
    .bind(outcome)
    .fetch_one(&mut superuser().await)
    .await
    .unwrap()
}

/// G1 criterion 1 (06 §5), POS-15: refund requests racing for one return's
/// remaining refundable amount, through the command path as `scanpay_app`.
/// Five K10 requests against a K30 return: exactly three are recorded, two
/// are refused `exceeds_refundable`, and a refused one leaves no row, event
/// or success audit behind. Each key then replays its own outcome, and a key
/// reused with another amount is a conflict.
#[tokio::test]
async fn pos15_concurrent_refund_requests_never_take_more_than_the_return_is_worth() {
    // Enough connections for every request to hold its own transaction.
    let pool = testing::app_pool(&options().await, 8).await;
    let shop = shop(100).await;
    let ret = uuid(
        &succeeded(record(&pool, &shop.manager_in, key(), shop.sale, &[line(1, 2)]).await),
        "return_id",
    );
    let keys: [IdempotencyKey; 5] = std::array::from_fn(|_| key());

    let (a, b, c, d, e) = tokio::join!(
        request(&pool, &shop.cashier, keys[0], ret, 1_000),
        request(&pool, &shop.cashier, keys[1], ret, 1_000),
        request(&pool, &shop.cashier, keys[2], ret, 1_000),
        request(&pool, &shop.cashier, keys[3], ret, 1_000),
        request(&pool, &shop.cashier, keys[4], ret, 1_000),
    );
    let outcomes: Vec<Outcome> = [a, b, c, d, e]
        .into_iter()
        .map(|r| r.expect("no request fails outright").outcome)
        .collect();
    let recorded: Vec<Option<Uuid>> = outcomes
        .iter()
        .map(|o| match o {
            Outcome::Succeeded(value) => Some(uuid(value, "refund_id")),
            Outcome::Refused(code) => {
                assert_eq!(code, "exceeds_refundable", "{outcomes:?}");
                None
            }
        })
        .collect();
    assert_eq!(
        recorded.iter().flatten().count(),
        3,
        "only what the return is worth: {outcomes:?}"
    );

    let (rows, total): (i64, i64) = sqlx::query_as(
        "SELECT count(*), coalesce(sum(amount_minor), 0)::bigint FROM retail.cash_refunds \
         WHERE return_id = $1",
    )
    .bind(ret)
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(
        (rows, total),
        (3, 3_000),
        "never more than the K30 returned"
    );
    let events: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM shared.outbox_events WHERE organization_id = $1 \
           AND event_type = 'cash_refund.requested' AND payload->>'return_id' = $2",
    )
    .bind(shop.org.as_uuid())
    .bind(ret.to_string())
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(events, 3, "a refused request asks workflow for nothing");
    assert_eq!(
        audits(shop.org, "request_cash_refund", "succeeded").await,
        3
    );
    assert_eq!(
        audits(shop.org, "request_cash_refund", "refused").await,
        2,
        "each refusal is audited (05 TX-8)"
    );

    // Every key replays what it got, and adds nothing.
    for (key, first) in keys.iter().zip(&recorded) {
        let again = request(&pool, &shop.cashier, *key, ret, 1_000)
            .await
            .unwrap();
        assert!(again.replayed);
        match (first, again.outcome) {
            (Some(refund), Outcome::Succeeded(value)) => {
                assert_eq!(uuid(&value, "refund_id"), *refund)
            }
            (None, Outcome::Refused(code)) => assert_eq!(code, "exceeds_refundable"),
            (first, other) => panic!("{first:?} replayed as {other:?}"),
        }
        assert!(matches!(
            request(&pool, &shop.cashier, *key, ret, 500).await,
            Err(CommandError::IdempotencyConflict)
        ));
    }
    let after: i64 =
        sqlx::query_scalar("SELECT count(*) FROM retail.cash_refunds WHERE return_id = $1")
            .bind(ret)
            .fetch_one(&mut superuser().await)
            .await
            .unwrap();
    assert_eq!(after, 3, "retries recorded nothing more");
    assert_eq!(audits(shop.org, "request_cash_refund", "refused").await, 2);
}

/// Slice 2 (ADR-018): at the till, the manager's PIN authorizes the return
/// the cashier rings up; shared checks the PIN and builds the `Terminal`,
/// built here directly as shared would. The return is the manager's,
/// audited with the till's cashier session and device; a cashier's PIN lacks
/// `return.authorize`.
#[tokio::test]
async fn slice_2_a_managers_pin_at_the_till_authorizes_a_return() {
    let pool = pool().await;
    let shop = shop(300).await;
    let by_manager = Terminal::at_till(&shop.cashier, shop.manager.user_id);
    let return_key = key();
    let returned = succeeded(
        db::record_return_at_till(
            &pool,
            &by_manager,
            return_key,
            "req-return",
            shop.sale,
            &[line(1, 1)],
            "Damaged",
        )
        .await,
    );
    assert_eq!(
        returned["authorized_by_user_id"],
        shop.manager.user_id.to_string()
    );
    let replay = db::record_return_at_till(
        &pool,
        &by_manager,
        return_key,
        "req-return",
        shop.sale,
        &[line(1, 1)],
        "Damaged",
    )
    .await
    .unwrap();
    assert!(replay.replayed);
    let (session, device): (Option<Uuid>, Option<Uuid>) = sqlx::query_as(
        "SELECT session_ref, device_ref FROM shared.audit_records \
         WHERE action = 'record_return' AND actor_ref = $1",
    )
    .bind(shop.manager.user_id)
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(
        (session, device),
        (
            Some(shop.cashier.cashier_session_id()),
            Some(shop.cashier.device_id())
        )
    );

    let by_cashier = Terminal::at_till(&shop.cashier, shop.cashier_user.user_id);
    assert_eq!(
        refused(
            db::record_return_at_till(
                &pool,
                &by_cashier,
                key(),
                "req-return",
                shop.sale,
                &[line(2, 1)],
                "Damaged",
            )
            .await
        ),
        "not_permitted"
    );
}

/// Slice 2: a lost reply. The return saved, but the till never heard, and
/// its cashier session ended. After signing in again, the same request with
/// the same key (and the PIN typed again) replays the saved return: never a
/// second one. The PIN is never kept to retry with.
#[tokio::test]
async fn slice_2_a_lost_reply_is_replayed_after_signing_in_again() {
    let pool = pool().await;
    let shop = shop(320).await;
    let return_key = key();
    let first = succeeded(
        db::record_return_at_till(
            &pool,
            &Terminal::at_till(&shop.cashier, shop.manager.user_id),
            return_key,
            "req-return",
            shop.sale,
            &[line(1, 1)],
            "Damaged",
        )
        .await,
    );
    let again_in = testing::seed_cashier_session(
        &options().await,
        &shop.cashier_user,
        shop.org,
        shop.cashier.device_id(),
    )
    .await;
    let old = db::record_return_at_till(
        &pool,
        &Terminal::at_till(&shop.cashier, shop.manager.user_id),
        return_key,
        "req-return",
        shop.sale,
        &[line(1, 1)],
        "Damaged",
    )
    .await;
    assert_eq!(
        refused(old),
        "session_not_active",
        "the ended session can't"
    );
    let new_cashier = authenticate_cashier(&pool, &again_in.token)
        .await
        .unwrap()
        .unwrap();
    let replayed = db::record_return_at_till(
        &pool,
        &Terminal::at_till(&new_cashier, shop.manager.user_id),
        return_key,
        "req-return",
        shop.sale,
        &[line(1, 1)],
        "Damaged",
    )
    .await
    .unwrap();
    assert!(replayed.replayed);
    let Outcome::Succeeded(again) = replayed.outcome else {
        panic!("refused")
    };
    assert_eq!(again["return_id"], first["return_id"]);
    let returns: i64 = sqlx::query_scalar("SELECT count(*) FROM retail.returns WHERE sale_id = $1")
        .bind(shop.sale)
        .fetch_one(&mut superuser().await)
        .await
        .unwrap();
    assert_eq!(returns, 1);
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
