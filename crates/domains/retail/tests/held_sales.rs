//! The offline review queue (Phase 3; POS-22; V17, decided by Mwapsam 25 Dec
//! 2026) against real PostgreSQL with the real roles: an offline sale that
//! needs a person's decision is held whole, not refused and not dropped; an
//! Owner or Manager (never the member who synced it) accepts it at the price
//! paid, flagged, or rejects it with a reason and it never becomes a sale.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL`. Uses `scanpay_retail_held_sales_test`.
//! Each test seeds its own organization.

use scanpay_retail::domain::tax::TaxRate;
use scanpay_retail::{
    db::{self, OfflineSale},
    domain::sale::ClientFigures,
};
use scanpay_tx::{CommandError, Completed, SignedIn};
use serde_json::{Value, json};
use sqlx::Connection;
use uuid::Uuid;

mod common;
use common::*;

async fn hold(shop: &Shop, sale: &OfflineSale) -> Value {
    let held = succeeded(sync(shop, sale).await);
    assert_eq!(held["status"], "held_for_review", "{held}");
    held
}

async fn accept(who: &SignedIn, sale: Uuid) -> Result<Completed, CommandError> {
    accept_with(who, sale, None).await
}

async fn accept_with(
    who: &SignedIn,
    sale: Uuid,
    stock: Option<db::StockDecision>,
) -> Result<Completed, CommandError> {
    db::accept_held_sale(
        &pool().await,
        who,
        confirmed(who, "accept_held_sale").await,
        "req-review",
        sale,
        stock,
        None,
    )
    .await
}

/// Accepts it as made by `maker`.
async fn accept_by(who: &SignedIn, sale: Uuid, maker: Uuid) -> Result<Completed, CommandError> {
    let pool = pool().await;
    db::accept_held_sale(
        &pool,
        who,
        confirmed(who, "accept_held_sale").await,
        "req",
        sale,
        None,
        Some(maker),
    )
    .await
}

async fn reject(who: &SignedIn, sale: Uuid, reason: &str) -> Result<Completed, CommandError> {
    db::reject_held_sale(
        &pool().await,
        who,
        confirmed(who, "reject_held_sale").await,
        "req-review",
        sale,
        reason,
    )
    .await
}

/// Two sodas sold at `price` each, paid with `received` (the figures follow).
async fn at_price(shop: &Shop, ago_ms: i64, counter: u32, price: i64) -> OfflineSale {
    let mut sale = two_sodas(shop, ago_ms, counter).await;
    sale.lines[0].unit_price_minor = price;
    sale.figures = ClientFigures {
        payable: k(2 * price),
        cash_received: k(5_000),
        change: k(5_000 - 2 * price),
    };
    sale
}

async fn held_status(org: scanpay_types::OrganizationId, sale: Uuid) -> String {
    sqlx::query_scalar(
        "SELECT status FROM retail.held_sales WHERE organization_id = $1 AND sale_id = $2",
    )
    .bind(org.as_uuid())
    .bind(sale)
    .fetch_one(&mut superuser().await)
    .await
    .unwrap()
}

#[tokio::test]
async fn pos22_each_reason_holds_the_sale_whole_and_a_retry_replays() {
    let shop = offline_shop(100).await;
    let old = two_sodas(&shop, 73 * HOUR_MS, 1).await;
    let held = hold(&shop, &old).await;
    assert_eq!(held["reasons"], json!(["too_old"]));
    assert_eq!(held["sale_id"], old.sale_id.to_string());
    assert_eq!(held["provisional_reference"], old.provisional_ref.as_str());
    assert_eq!(hold(&shop, &old).await, held, "a retry replays");

    let changed = at_price(&shop, HOUR_MS, 2, 1_400).await;
    assert_eq!(
        hold(&shop, &changed).await["reasons"],
        json!(["price_changed"])
    );

    sqlx::query("UPDATE retail.products SET active = false, version = version + 1 WHERE id = $1")
        .bind(shop.bread)
        .execute(&mut superuser().await)
        .await
        .unwrap();
    let mut gone = at_price(&shop, HOUR_MS, 3, 2_500).await;
    gone.lines[0].product_id = shop.bread;
    gone.figures = ClientFigures {
        payable: k(5_000),
        cash_received: k(5_000),
        change: k(0),
    };
    assert_eq!(
        hold(&shop, &gone).await["reasons"],
        json!(["product_inactive"])
    );

    let both = at_price(&shop, 80 * HOUR_MS, 4, 1_400).await;
    assert_eq!(
        hold(&shop, &both).await["reasons"],
        json!(["too_old", "price_changed"])
    );

    assert_eq!(count("held_sales", shop.org).await, 4);
    assert_eq!(
        count("pos_sales", shop.org).await,
        0,
        "a held sale is not a sale"
    );
    assert_eq!(count("receipts", shop.org).await, 0);
    assert_eq!(count("offline_sales", shop.org).await, 0);

    let mut other = old.clone();
    other.lines[0].quantity = 3;
    assert!(matches!(
        sync(&shop, &other).await,
        Err(CommandError::IdempotencyConflict)
    ));
}

#[tokio::test]
async fn pos22_a_closed_session_holds_the_sale_and_bad_figures_or_references_are_still_refused() {
    let shop = offline_shop(110).await;
    let wrong = at_price(&shop, 80 * HOUR_MS, 1, 1_400).await;
    let mut bad = at_price(&shop, 80 * HOUR_MS, 9, 1_400).await;
    bad.figures.payable = k(2_799);
    assert_eq!(refused(sync(&shop, &bad).await), "total_mismatch");
    let mut bad_ref = at_price(&shop, 80 * HOUR_MS, 2, 1_400).await;
    bad_ref.provisional_ref = "P-NOPE-000002".to_owned();
    assert_eq!(
        refused(sync(&shop, &bad_ref).await),
        "provisional_reference_invalid"
    );
    let first = hold(&shop, &wrong).await;
    let mut again = at_price(&shop, 80 * HOUR_MS, 3, 1_400).await;
    again.provisional_ref = wrong.provisional_ref.clone();
    assert_eq!(
        refused(sync(&shop, &again).await),
        "provisional_reference_taken",
        "a held sale holds its reference"
    );
    assert_eq!(first["reasons"], json!(["too_old", "price_changed"]));
    // The cashier's own waiting sale is decided before the till is closed.
    succeeded(reject(&shop.manager_in, wrong.sale_id, "not our sale").await);

    succeeded(
        db::close_till_session(
            &pool().await,
            &shop.cashier,
            key(),
            "req",
            shop.till_session,
            k(10_000),
        )
        .await,
    );
    let late = two_sodas(&shop, HOUR_MS, 4).await;
    assert_eq!(
        hold(&shop, &late).await["reasons"],
        json!(["session_closed"])
    );
    assert_eq!(count("pos_sales", shop.org).await, 0);
}

#[tokio::test]
async fn pos22_a_manager_accepts_a_held_sale_at_the_price_paid_and_it_is_flagged() {
    let shop = offline_shop(120).await;
    let changed = at_price(&shop, HOUR_MS, 1, 1_400).await;
    hold(&shop, &changed).await;
    let old = two_sodas(&shop, 80 * HOUR_MS, 2).await;
    hold(&shop, &old).await;

    let done = succeeded(accept(&shop.manager_in, changed.sale_id).await);
    assert_eq!(done["state"], "completed");
    assert_eq!(done["payable_minor"], 2_800, "the price the device charged");
    assert_eq!(done["lines"][0]["unit_price_minor"], 1_400);
    assert_eq!(done["review_flags"], json!(["price_changed"]));
    assert_eq!(
        done["provisional_reference"],
        changed.provisional_ref.as_str()
    );
    assert!(done["receipt_number"].as_str().unwrap().starts_with("B01-"));
    assert_eq!(held_status(shop.org, changed.sale_id).await, "accepted");
    let cash: i64 = sqlx::query_scalar(
        "SELECT sum(amount_minor)::bigint FROM retail.cash_movements \
         WHERE organization_id = $1 AND kind = 'sale_in' AND till_session_id = $2",
    )
    .bind(shop.org.as_uuid())
    .bind(shop.till_session)
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(cash, 5_000, "the cash goes on the till's open session");
    let (created_by,): (Uuid,) =
        sqlx::query_as("SELECT created_by_user_id FROM retail.pos_sales WHERE id = $1")
            .bind(changed.sale_id)
            .fetch_one(&mut superuser().await)
            .await
            .unwrap();
    assert_eq!(
        created_by, shop.cashier_user.user_id,
        "the cashier who synced it"
    );

    let again = db::accept_held_sale(
        &pool().await,
        &shop.manager_in,
        confirmed(&shop.manager_in, "accept_held_sale").await,
        "req",
        changed.sale_id,
        None,
        None,
    )
    .await;
    assert_eq!(refused(again), "held_sale_not_open");
    assert_eq!(count("pos_sales", shop.org).await, 1);

    let old_done = succeeded(accept(&shop.owner, old.sale_id).await);
    assert_eq!(old_done["review_flags"], json!(["too_old"]));
    assert_eq!(old_done["payable_minor"], 3_000);
    assert_eq!(count("offline_sales", shop.org).await, 2);
}

#[tokio::test]
async fn pos22_accepting_waits_for_an_open_session_and_a_retry_replays() {
    let shop = offline_shop(130).await;
    succeeded(
        db::close_till_session(
            &pool().await,
            &shop.cashier,
            key(),
            "req",
            shop.till_session,
            k(10_000),
        )
        .await,
    );
    let late = two_sodas(&shop, HOUR_MS, 1).await;
    hold(&shop, &late).await;
    assert_eq!(
        refused(accept(&shop.manager_in, late.sale_id).await),
        "session_closed"
    );
    assert_eq!(held_status(shop.org, late.sale_id).await, "held");

    let opened = succeeded(
        db::open_till_session(
            &pool().await,
            &shop.cashier,
            key(),
            "req",
            shop.cashier.till_id(),
            k(5_000),
        )
        .await,
    );
    let session = uuid(&opened, "till_session_id");
    let k1 = confirmed(&shop.manager_in, "accept_held_sale").await;
    let first = succeeded(
        db::accept_held_sale(
            &pool().await,
            &shop.manager_in,
            k1,
            "req",
            late.sale_id,
            None,
            None,
        )
        .await,
    );
    let replay = succeeded(
        db::accept_held_sale(
            &pool().await,
            &shop.manager_in,
            k1,
            "req",
            late.sale_id,
            None,
            None,
        )
        .await,
    );
    assert_eq!(first, replay);
    assert_eq!(
        first["till_session_id"],
        session.to_string(),
        "the new session"
    );
    assert_eq!(first["review_flags"], json!(["session_closed"]));
}

#[tokio::test]
async fn pos22_a_rejection_keeps_a_record_and_never_makes_a_sale() {
    let shop = offline_shop(140).await;
    let changed = at_price(&shop, HOUR_MS, 1, 1_400).await;
    hold(&shop, &changed).await;
    assert_eq!(
        refused(reject(&shop.manager_in, changed.sale_id, "  ").await),
        "reason_required"
    );
    let done = succeeded(reject(&shop.manager_in, changed.sale_id, "not our price").await);
    assert_eq!(done["status"], "rejected");
    assert_eq!(done["reject_reason"], "not our price");
    assert_eq!(held_status(shop.org, changed.sale_id).await, "rejected");
    assert_eq!(count("pos_sales", shop.org).await, 0);
    assert_eq!(count("receipts", shop.org).await, 0);
    assert_eq!(
        refused(accept(&shop.manager_in, changed.sale_id).await),
        "held_sale_not_open"
    );
    assert_eq!(
        refused(reject(&shop.manager_in, changed.sale_id, "again").await),
        "held_sale_not_open"
    );
    assert_eq!(
        refused(reject(&shop.manager_in, Uuid::now_v7(), "who").await),
        "held_sale_not_found"
    );
}

#[tokio::test]
async fn pos22_only_an_owner_or_manager_reviews_and_never_the_one_who_synced_it() {
    let shop = offline_shop(150).await;
    let changed = at_price(&shop, HOUR_MS, 1, 1_400).await;
    hold(&shop, &changed).await;
    let cashier_in = signed_in(&pool().await, &shop.cashier_user, shop.org).await;
    assert_eq!(
        refused(accept(&cashier_in, changed.sale_id).await),
        "not_permitted"
    );
    assert_eq!(
        refused(reject(&cashier_in, changed.sale_id, "no").await),
        "not_permitted"
    );
    assert!(matches!(
        db::list_held_sales(
            &pool().await,
            db::SaleReader::Member(&cashier_in),
            None,
            None,
            50,
            None
        )
        .await,
        Err(CommandError::Refused("not_permitted"))
    ));

    // A Manager who syncs a sale at a till of their own cannot review it.
    let till = scanpay_tx::testing::seed_till(&options().await, shop.org).await;
    let at = at_till(&pool().await, &shop.manager, shop.org, till).await;
    succeeded(db::open_till_session(&pool().await, &at, key(), "req", till, k(1_000)).await);
    let made = now_ms().await - HOUR_MS;
    let code: String = sqlx::query_scalar("SELECT code FROM retail.tills WHERE id = $1")
        .bind(till)
        .fetch_one(&mut superuser().await)
        .await
        .unwrap();
    let own = OfflineSale {
        sale_id: id_at(made),
        lines: vec![scanpay_retail::db::OfflineLine {
            product_id: shop.soda,
            quantity: 2,
            unit_price_minor: 1_400,
        }],
        made_at_ms: made,
        provisional_ref: format!("P-{code}-000001"),
        figures: ClientFigures {
            payable: k(2_800),
            cash_received: k(2_800),
            change: k(0),
        },
        till_session_id: None,
    };
    let held = succeeded(db::sync_sale(&pool().await, &at, "req", &own).await);
    assert_eq!(held["status"], "held_for_review");
    assert_eq!(
        refused(accept(&shop.manager_in, own.sale_id).await),
        "self_review"
    );
    assert_eq!(
        refused(reject(&shop.manager_in, own.sale_id, "mine").await),
        "self_review"
    );
    succeeded(accept(&shop.owner, own.sale_id).await);
}

#[tokio::test]
async fn pos22_the_queue_lists_held_sales_with_their_reasons_and_is_the_organizations_own() {
    let shop = offline_shop(160).await;
    let other = common::shop(170).await;
    let a = at_price(&shop, HOUR_MS, 1, 1_400).await;
    let b = two_sodas(&shop, 80 * HOUR_MS, 2).await;
    hold(&shop, &a).await;
    hold(&shop, &b).await;
    succeeded(reject(&shop.manager_in, a.sale_id, "no").await);

    let all = db::list_held_sales(
        &pool().await,
        db::SaleReader::Member(&shop.manager_in),
        None,
        None,
        50,
        None,
    )
    .await
    .unwrap();
    assert_eq!(all.held.len(), 2);
    assert_eq!(
        all.held[0]["sale_id"],
        a.sale_id.to_string(),
        "newest first"
    );
    assert_eq!(all.held[0]["reasons"], json!(["price_changed"]));
    assert_eq!(all.held[0]["status"], "rejected");
    assert_eq!(all.held[1]["reasons"], json!(["too_old"]));
    assert_eq!(all.held[0]["lines"][0]["quantity"], 2);
    assert!(all.next_cursor.is_none());
    let open = db::list_held_sales(
        &pool().await,
        db::SaleReader::Member(&shop.manager_in),
        Some("held"),
        None,
        50,
        None,
    )
    .await
    .unwrap();
    assert_eq!(open.held.len(), 1);
    assert_eq!(open.held[0]["sale_id"], b.sale_id.to_string());
    let page = db::list_held_sales(
        &pool().await,
        db::SaleReader::Member(&shop.manager_in),
        None,
        None,
        1,
        None,
    )
    .await
    .unwrap();
    assert_eq!(page.held.len(), 1);
    assert_eq!(page.next_cursor, Some(a.sale_id));

    let theirs = db::list_held_sales(
        &pool().await,
        db::SaleReader::Member(&other.manager_in),
        None,
        None,
        50,
        None,
    )
    .await
    .unwrap();
    assert!(theirs.held.is_empty());
    assert_eq!(
        refused(accept(&other.manager_in, b.sale_id).await),
        "held_sale_not_found",
        "another organization's held sale is out of reach"
    );
}

#[tokio::test]
async fn pos22_a_sale_synced_while_another_cashier_has_the_session_is_held_not_refused() {
    let shop = offline_shop(200).await;
    succeeded(
        db::close_till_session(
            &pool().await,
            &shop.cashier,
            key(),
            "req",
            shop.till_session,
            k(10_000),
        )
        .await,
    );
    // The next shift: another cashier opens the till.
    let till: Uuid = sqlx::query_scalar("SELECT id FROM retail.tills WHERE organization_id = $1")
        .bind(shop.org.as_uuid())
        .fetch_one(&mut superuser().await)
        .await
        .unwrap();
    let next = member(shop.org, 169, "cashier").await;
    let at = at_till(&pool().await, &next, shop.org, till).await;
    succeeded(db::open_till_session(&pool().await, &at, key(), "req", till, k(1_000)).await);
    backdate_open_sessions(shop.org).await;

    let sale = two_sodas(&shop, HOUR_MS, 1).await;
    let held = hold(&shop, &sale).await;
    assert_eq!(held["reasons"], json!(["session_closed"]));
    let again = hold(&shop, &sale).await;
    assert_eq!(held, again, "a retry replays the hold");
    assert_eq!(count("held_sales", shop.org).await, 1);
}

async fn close(shop: &Shop, who: &scanpay_tx::Cashier, session: Uuid, counted: i64) {
    let pool = pool().await;
    let closed = db::close_till_session(&pool, who, key(), "req", session, k(counted)).await;
    assert_eq!(
        succeeded(closed)["state"],
        "closed",
        "{}",
        shop.till_session
    );
}

async fn open(who: &scanpay_tx::Cashier, float: i64) -> Uuid {
    let pool = pool().await;
    let opened = db::open_till_session(&pool, who, key(), "req", who.till_id(), k(float)).await;
    uuid(&succeeded(opened), "till_session_id")
}

async fn expected_in(session: Uuid) -> i64 {
    sqlx::query_scalar(
        "SELECT sum(CASE WHEN kind = 'change_out' THEN -amount_minor ELSE amount_minor END)::bigint \
         FROM retail.cash_movements WHERE till_session_id = $1",
    )
    .bind(session)
    .fetch_one(&mut superuser().await)
    .await
    .unwrap()
}

/// Mwapsam, 1 Jan 2027: one cashier's cash never lands on another's.
#[tokio::test]
async fn accountability_an_accepted_sale_waits_for_its_makers_own_session() {
    let shop = offline_shop(500).await;
    let sale = at_price(&shop, HOUR_MS, 1, 1_400).await;
    close(&shop, &shop.cashier, shop.till_session, 10_000).await;
    hold(&shop, &sale).await;

    let next = member(shop.org, 509, "cashier").await;
    let next = at_till(&pool().await, &next, shop.org, shop.cashier.till_id()).await;
    let theirs = open(&next, 1_000).await;
    assert_eq!(
        refused(accept(&shop.manager_in, sale.sale_id).await),
        "session_not_makers"
    );
    assert_eq!(held_status(shop.org, sale.sale_id).await, "held");
    assert_eq!(expected_in(theirs).await, 1_000, "not theirs to answer for");
    close(&shop, &next, theirs, 1_000).await;

    let own = open(&shop.cashier, 2_000).await;
    let done = succeeded(accept(&shop.manager_in, sale.sale_id).await);
    assert_eq!(uuid(&done, "till_session_id"), own);
    assert_eq!(expected_in(own).await, 2_000 + 2_800);
}

/// Puts a till session's start and end at these many minutes ago.
async fn set_times(session: Uuid, opened: i32, closed: Option<i32>) {
    let mut conn = superuser().await;
    sqlx::query("SET session_replication_role = replica")
        .execute(&mut conn)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE retail.till_sessions SET \
           opened_at = clock_timestamp() - make_interval(mins => $2), \
           closed_at = clock_timestamp() - make_interval(mins => $3) WHERE id = $1",
    )
    .bind(session)
    .bind(opened)
    .bind(closed)
    .execute(&mut conn)
    .await
    .unwrap();
}

const MINUTE_MS: i64 = 60_000;

/// Ann (the shop's cashier) had the till from 200 to `closed` minutes ago,
/// and Ben has had it since `opened` minutes ago: Ben and his session.
async fn handed_over(shop: &Shop, n: u32, closed: i32, opened: i32) -> (scanpay_tx::Cashier, Uuid) {
    close(shop, &shop.cashier, shop.till_session, 10_000).await;
    set_times(shop.till_session, 200, Some(closed)).await;
    let ben = member(shop.org, n, "cashier").await;
    let ben = at_till(&pool().await, &ben, shop.org, shop.cashier.till_id()).await;
    let his = open(&ben, 1_000).await;
    set_times(his, opened, None).await;
    (ben, his)
}

/// The makers the review queue offers for the sale.
async fn possible_makers(shop: &Shop, sale: Uuid) -> Vec<String> {
    let page = db::list_held_sales(
        &pool().await,
        db::SaleReader::Member(&shop.manager_in),
        None,
        None,
        50,
        None,
    )
    .await;
    let held = page.unwrap().held;
    let row = held.iter().find(|h| h["sale_id"] == sale.to_string());
    let makers = row.unwrap()["possible_maker_user_ids"]
        .as_array()
        .unwrap()
        .clone();
    makers
        .iter()
        .map(|m| m.as_str().unwrap().to_owned())
        .collect()
}

/// An unsent sale uploaded after the next cashier signed in: whoever uploaded
/// it is never taken to have made it, whether the device's clock puts it in
/// the last session, between the two, or (running fast) in the next one.
#[tokio::test]
async fn accountability_a_sale_uploaded_by_the_next_cashier_is_never_taken_as_theirs() {
    for (n, made_ago) in [(510u32, 60i64), (520, 23), (530, 18)] {
        let shop = offline_shop(n).await;
        let sale = at_price(&shop, made_ago * MINUTE_MS, 1, 1_400).await;
        let (ben, his) = handed_over(&shop, n + 9, 25, 20).await;
        let held = succeeded(db::sync_sale(&pool().await, &ben, "req", &sale).await);
        assert_eq!(held["status"], "held_for_review", "{held}");
        assert_eq!(
            refused(accept(&shop.manager_in, sale.sale_id).await),
            "maker_unclear",
            "made {made_ago} minutes ago"
        );
        let ann = shop.cashier.user_id();
        let mut both = [ann, ben.user_id()].map(|u| u.to_string());
        both.sort();
        assert_eq!(possible_makers(&shop, sale.sale_id).await, both);
        assert_eq!(
            refused(accept_by(&shop.manager_in, sale.sale_id, Uuid::now_v7()).await),
            "not_a_possible_maker"
        );
        // The manager says Ann made it: it waits for Ann's own session.
        assert_eq!(
            refused(accept_by(&shop.manager_in, sale.sale_id, ann).await),
            "session_not_makers"
        );
        assert_eq!(expected_in(his).await, 1_000, "never on Ben's");
        close(&shop, &ben, his, 1_000).await;
        let hers = open(&shop.cashier, 2_000).await;
        let done = succeeded(accept_by(&shop.manager_in, sale.sale_id, ann).await);
        assert_eq!(uuid(&done, "till_session_id"), hers);
        assert_eq!(uuid(&done, "created_by_user_id"), ann, "recorded as Ann's");
        let reason = audited_reason("accept_held_sale", sale.sale_id).await;
        assert!(reason.unwrap().contains(&ann.to_string()), "who was named");
    }
}

/// A slow clock puts one's own sale in the last cashier's session. Before, it
/// could only be rejected.
#[tokio::test]
async fn accountability_a_slow_clock_never_costs_a_cashier_their_own_sale() {
    let shop = offline_shop(540).await;
    // Ben opened 20 minutes ago, and sold 18 minutes ago on a device 9 slow.
    let sale = two_sodas(&shop, 27 * MINUTE_MS, 1).await;
    let (ben, his) = handed_over(&shop, 549, 22, 20).await;
    let held = succeeded(db::sync_sale(&pool().await, &ben, "req", &sale).await);
    assert_eq!(held["reasons"], json!(["session_closed"]));
    assert_eq!(
        refused(accept(&shop.manager_in, sale.sale_id).await),
        "maker_unclear"
    );
    let done = succeeded(accept_by(&shop.manager_in, sale.sale_id, ben.user_id()).await);
    assert_eq!(uuid(&done, "till_session_id"), his);
}

/// A manager who takes the till over to cash it up uploads the cashier's
/// unsent sale: it still goes on that cashier's session.
#[tokio::test]
async fn accountability_a_takeover_keeps_the_cashiers_sale_on_their_session() {
    let shop = offline_shop(550).await;
    let sale = at_price(&shop, HOUR_MS, 1, 1_400).await;
    let till = shop.cashier.till_id();
    let takeover = at_till(&pool().await, &shop.manager, shop.org, till).await;
    let held = succeeded(db::sync_sale(&pool().await, &takeover, "req", &sale).await);
    assert_eq!(held["status"], "held_for_review", "{held}");
    assert_eq!(
        refused(accept(&shop.owner, sale.sale_id).await),
        "maker_unclear"
    );
    let ann = shop.cashier.user_id();
    let done = succeeded(accept_by(&shop.owner, sale.sale_id, ann).await);
    assert_eq!(uuid(&done, "till_session_id"), shop.till_session);
    assert_eq!(uuid(&done, "created_by_user_id"), ann);
}

/// Nobody who may have made a sale decides whose it is (R7): not by naming
/// themselves, and not by putting it, and its cash, on someone else.
#[tokio::test]
async fn accountability_one_who_may_have_made_a_sale_never_decides_whose_it_is() {
    let shop = offline_shop(560).await;
    let sale = at_price(&shop, HOUR_MS, 1, 1_400).await;
    close(&shop, &shop.cashier, shop.till_session, 10_000).await;
    set_times(shop.till_session, 200, Some(70)).await;
    let till = shop.cashier.till_id();
    let manager = at_till(&pool().await, &shop.manager, shop.org, till).await;
    let theirs = open(&manager, 1_000).await;
    set_times(theirs, 65, None).await;
    let other = member(shop.org, 569, "cashier").await;
    let other = at_till(&pool().await, &other, shop.org, till).await;
    let held = succeeded(db::sync_sale(&pool().await, &other, "req", &sale).await);
    assert_eq!(held["status"], "held_for_review", "{held}");
    let named = shop.manager.user_id;
    for maker in [
        Some(named),
        Some(other.user_id()),
        Some(shop.cashier.user_id()),
        None,
    ] {
        let pool = pool().await;
        let who = &shop.manager_in;
        let accepted = db::accept_held_sale(
            &pool,
            who,
            confirmed(who, "accept_held_sale").await,
            "req",
            sale.sale_id,
            None,
            maker,
        )
        .await;
        assert_eq!(refused(accepted), "self_review", "{maker:?}");
    }
    succeeded(accept_by(&shop.owner, sale.sale_id, named).await);
}

/// A sale of `shop` the manager may have made, uploaded by another cashier,
/// while the till is open in the manager's name.
async fn maybe_the_managers(shop: &Shop, sale: &OfflineSale, n: u32) {
    close(shop, &shop.cashier, shop.till_session, 10_000).await;
    set_times(shop.till_session, 200, Some(70)).await;
    let till = shop.cashier.till_id();
    let manager = at_till(&pool().await, &shop.manager, shop.org, till).await;
    set_times(open(&manager, 1_000).await, 65, None).await;
    let other = member(shop.org, n, "cashier").await;
    let other = at_till(&pool().await, &other, shop.org, till).await;
    let held = succeeded(db::sync_sale(&pool().await, &other, "req", sale).await);
    assert_eq!(held["status"], "held_for_review", "{held}");
}

async fn set_member(shop: &Shop, user: Uuid, status: &str) {
    let mut conn = superuser().await;
    sqlx::query("SET session_replication_role = replica")
        .execute(&mut conn)
        .await
        .unwrap();
    let done = sqlx::query(
        "UPDATE organization.memberships SET status = $3 \
         WHERE organization_id = $1 AND user_id = $2",
    )
    .bind(shop.org.as_uuid())
    .bind(user)
    .bind(status)
    .execute(&mut conn)
    .await
    .unwrap();
    assert_eq!(done.rows_affected(), 1);
}

const MAY_HAVE_MADE: &str =
    "the reviewer may have made this sale; nobody else here could review it";

/// Dropping a sale leaves its cash expected in no drawer, so one who may have
/// made it drops it only when nobody else could, and the audit says so
/// (review of pull request 34, Mwapsam, 1 Jan 2027).
#[tokio::test]
async fn accountability_one_who_may_have_made_a_sale_rejects_it_only_when_nobody_else_can() {
    let shop = offline_shop(590).await;
    let sale = at_price(&shop, HOUR_MS, 1, 1_400).await;
    maybe_the_managers(&shop, &sale, 599).await;
    assert_eq!(
        refused(reject(&shop.manager_in, sale.sale_id, "never sold").await),
        "self_review",
        "the Owner could review it"
    );
    assert_eq!(held_status(shop.org, sale.sale_id).await, "held");

    // The Owner gone, nobody else can: allowed, and marked.
    let owner = shop.owner.user_id();
    set_member(&shop, owner, "suspended").await;
    assert_eq!(
        refused(accept_by(&shop.manager_in, sale.sale_id, shop.cashier.user_id()).await),
        "self_review",
        "but never to put it on someone else"
    );
    succeeded(reject(&shop.manager_in, sale.sale_id, "never sold").await);
    let reason = audited_reason("reject_held_sale", sale.sale_id).await;
    assert_eq!(reason.as_deref(), Some(MAY_HAVE_MADE));
}

/// Another reviewer who may have made it too is no one to leave it to.
#[tokio::test]
async fn accountability_a_reviewer_who_may_also_have_made_a_sale_does_not_count_as_another() {
    let shop = offline_shop(600).await;
    let sale = at_price(&shop, HOUR_MS, 1, 1_400).await;
    close(&shop, &shop.cashier, shop.till_session, 10_000).await;
    set_times(shop.till_session, 200, Some(75)).await;
    let (pool, till) = (pool().await, shop.cashier.till_id());
    let second = member(shop.org, 609, "manager").await;
    let second_in = signed_in(&pool, &second, shop.org).await;
    let second = at_till(&pool, &second, shop.org, till).await;
    set_times(open(&second, 1_000).await, 65, None).await;
    let first = at_till(&pool, &shop.manager, shop.org, till).await;
    succeeded(db::sync_sale(&pool, &first, "req", &sale).await);
    set_member(&shop, shop.owner.user_id(), "suspended").await;
    assert_eq!(
        refused(reject(&shop.manager_in, sale.sale_id, "no").await),
        "self_review",
        "who uploaded it never reviews it while another member is active"
    );
    succeeded(reject(&second_in, sale.sale_id, "no").await);
    let reason = audited_reason("reject_held_sale", sale.sale_id).await;
    assert_eq!(reason.as_deref(), Some(MAY_HAVE_MADE));
}

/// Closing a held sale as a duplicate drops it just as rejecting it does.
#[tokio::test]
async fn accountability_one_who_may_have_made_a_sale_never_calls_it_a_duplicate() {
    let shop = offline_shop(610).await;
    let sale = two_sodas(&shop, 0, 1).await;
    online_paid(&shop, sale.sale_id, &[(shop.soda, 2)], 3_000).await;
    close(&shop, &shop.cashier, shop.till_session, 13_000).await;
    let till = shop.cashier.till_id();
    let manager = at_till(&pool().await, &shop.manager, shop.org, till).await;
    open(&manager, 1_000).await;
    hold(&shop, &sale).await;
    let duplicate = async |who: &SignedIn| {
        resolve(who, sale.sale_id, db::Resolution::Duplicate, "already paid").await
    };
    assert_eq!(refused(duplicate(&shop.manager_in).await), "self_review");
    set_member(&shop, shop.owner.user_id(), "suspended").await;
    succeeded(duplicate(&shop.manager_in).await);
    let reason = audited_reason("resolve_held_sale", sale.sale_id).await;
    assert_eq!(reason, Some(format!("{MAY_HAVE_MADE}; already paid")));
}

/// A held copy never completes a sale of another till: its stock and its
/// count would be read in one branch and moved in another.
#[tokio::test]
async fn accountability_a_held_sale_never_completes_one_of_another_till() {
    let shop = offline_shop(620).await;
    let pool = pool().await;
    let sale = two_sodas(&shop, 0, 1).await;
    let till = scanpay_tx::testing::seed_till(&options().await, shop.org).await;
    let elsewhere = at_till(&pool, &shop.cashier_user, shop.org, till).await;
    let opened = db::open_till_session(&pool, &elsewhere, key(), "req", till, k(500)).await;
    let session = uuid(&succeeded(opened), "till_session_id");
    let lines = [db::SaleLineRequest {
        product_id: shop.soda,
        quantity: 2,
    }];
    succeeded(db::create_sale(&pool, &elsewhere, "req", sale.sale_id, &lines).await);
    hold(&shop, &sale).await;
    let reconcile = db::Resolution::Reconcile;
    assert_eq!(
        refused(resolve(&shop.manager_in, sale.sale_id, reconcile, "same").await),
        "not_same_transaction"
    );
    assert_eq!(expected_in(session).await, 500);
    assert_eq!(held_status(shop.org, sale.sale_id).await, "held");
}

/// Each branch must be accountable on its own (Mwapsam, 1 Jan 2027): a sale
/// made before its till moved to another branch is not that branch's.
#[tokio::test]
async fn accountability_a_sale_stays_with_the_branch_its_till_was_in() {
    let shop = offline_shop(580).await;
    let pool = pool().await;
    let sale = at_price(&shop, HOUR_MS, 1, 1_400).await;
    close(&shop, &shop.cashier, shop.till_session, 10_000).await;
    hold(&shop, &sale).await;
    let (first, second, _) = second_branch(&shop, 589).await;
    for branch in [first, second] {
        let of = (shop.soda, Some(branch));
        let counted = db::start_stock_tracking(&pool, &shop.owner, key(), "req", of, 50).await;
        succeeded(counted);
    }
    let till = shop.cashier.till_id();
    let move_to = async |branch| {
        succeeded(db::move_till(&pool, &shop.owner, key(), "req", till, branch).await);
    };
    move_to(second).await;
    let there = open(&shop.cashier, 1_000).await;
    let skip = Some(db::StockDecision::Deduct);
    assert_eq!(
        refused(accept_with(&shop.manager_in, sale.sale_id, skip).await),
        "till_in_another_branch"
    );
    // One made there and uploaded after the move, too.
    let unsent = two_sodas(&shop, HOUR_MS, 2).await;
    hold(&shop, &unsent).await;
    assert_eq!(
        refused(accept_with(&shop.manager_in, unsent.sale_id, skip).await),
        "till_in_another_branch"
    );
    assert_eq!(expected_in(there).await, 1_000);
    close(&shop, &shop.cashier, there, 1_000).await;
    move_to(first).await;
    let back = open(&shop.cashier, 2_000).await;
    let done = succeeded(accept_with(&shop.manager_in, sale.sale_id, skip).await);
    assert_eq!(uuid(&done, "till_session_id"), back);
    let levels: Vec<(Uuid, i64)> = sqlx::query_as(
        "SELECT branch_ref, on_hand FROM retail.stock_levels WHERE organization_id = $1",
    )
    .bind(shop.org.as_uuid())
    .fetch_all(&mut superuser().await)
    .await
    .unwrap();
    assert!(
        levels.contains(&(first, 48)) && levels.contains(&(second, 50)),
        "{levels:?}"
    );
}

/// A held copy completes the online sale it is a copy of in the session of
/// the cashier who made it, whoever uploaded it, and in no one else's.
#[tokio::test]
async fn accountability_reconciling_puts_the_cash_where_it_was_taken() {
    let shop = offline_shop(570).await;
    let sale = two_sodas(&shop, 0, 1).await;
    online_open(&shop, sale.sale_id, &[(shop.soda, 2)]).await;
    let other = member(shop.org, 579, "cashier").await;
    let other = at_till(&pool().await, &other, shop.org, shop.cashier.till_id()).await;
    let held = succeeded(db::sync_sale(&pool().await, &other, "req", &sale).await);
    assert_eq!(held["status"], "held_for_review", "{held}");
    let reconcile = async |made_by: Option<Uuid>| {
        let resolve = db::Resolve {
            resolution: db::Resolution::Reconcile,
            reason: "same sale",
            stock: None,
            made_by,
        };
        let (pool, who) = (pool().await, &shop.manager_in);
        db::resolve_held_sale(
            &pool,
            who,
            confirmed(who, "resolve_held_sale").await,
            "req",
            sale.sale_id,
            resolve,
        )
        .await
    };
    assert_eq!(refused(reconcile(None).await), "maker_unclear");
    assert_eq!(
        refused(reconcile(Some(other.user_id())).await),
        "session_not_makers",
        "the sale is in Ann's session"
    );
    succeeded(reconcile(Some(shop.cashier.user_id())).await);
    assert_eq!(expected_in(shop.till_session).await, 10_000 + 3_000);
}

#[tokio::test]
async fn pos22_a_sale_made_before_the_open_session_began_is_held() {
    // The session opened just now; the device made the sale an hour ago, in
    // an earlier session whose cash was counted when it closed.
    let shop = shop(180).await;
    let sale = two_sodas(&shop, HOUR_MS, 1).await;
    let held = hold(&shop, &sale).await;
    assert_eq!(held["reasons"], json!(["session_closed"]));
    assert_eq!(count("pos_sales", shop.org).await, 0);
}

#[tokio::test]
async fn v23_an_accepted_sale_takes_the_rate_in_force_when_it_was_made() {
    let shop = offline_shop(190).await;
    let old = two_sodas(&shop, 80 * HOUR_MS, 1).await;
    hold(&shop, &old).await;
    succeeded(
        db::create_tax_rate(
            &pool().await,
            &shop.owner,
            key(),
            "req",
            TaxRate::parse_percent("16").unwrap(),
            None,
        )
        .await,
    );
    let done = succeeded(accept(&shop.manager_in, old.sale_id).await);
    assert!(
        done["tax"].is_null(),
        "made 80 hours ago, before the rate started: {done}"
    );
}

#[tokio::test]
async fn v17_a_sale_id_already_used_online_is_held_as_sale_exists_and_never_doubled() {
    let shop = offline_shop(300).await;
    let sale = two_sodas(&shop, 60_000, 1).await;
    // The online sale with this id was created and its answer was lost.
    succeeded(
        db::create_sale(
            &pool().await,
            &shop.cashier,
            "req",
            sale.sale_id,
            &[db::SaleLineRequest {
                product_id: shop.soda,
                quantity: 2,
            }],
        )
        .await,
    );
    let held = hold(&shop, &sale).await;
    assert_eq!(held["reasons"], json!(["sale_exists"]));
    assert_eq!(hold(&shop, &sale).await, held, "a retry replays the hold");
    assert_eq!(
        count("pos_sales", shop.org).await,
        1,
        "the online sale stands"
    );
    assert_eq!(count("held_sales", shop.org).await, 1);

    // It cannot be accepted over the existing sale; a reviewer who finds a
    // duplicate rejects it, and no revenue or stock is recorded twice.
    assert_eq!(
        refused(accept(&shop.manager_in, sale.sale_id).await),
        "sale_exists"
    );
    assert_eq!(held_status(shop.org, sale.sale_id).await, "held");
    succeeded(
        reject(
            &shop.manager_in,
            sale.sale_id,
            "duplicate of the online sale",
        )
        .await,
    );
    assert_eq!(held_status(shop.org, sale.sale_id).await, "rejected");
    assert_eq!(count("pos_sales", shop.org).await, 1);
    assert_eq!(count("offline_sales", shop.org).await, 0);
}

/// A sale held for its age, then a count recorded after it was made.
async fn held_then_counted(n: u32) -> (Shop, OfflineSale) {
    let shop = offline_shop(n).await;
    let old = two_sodas(&shop, 80 * HOUR_MS, 1).await;
    hold(&shop, &old).await;
    succeeded(
        db::start_stock_tracking(&pool().await, &shop.owner, key(), "req", shop.soda, 50).await,
    );
    (shop, old)
}

#[tokio::test]
async fn v17_accepting_a_sale_a_count_may_cover_needs_the_reviewers_stock_decision() {
    let (shop, old) = held_then_counted(440).await;
    // Not decided for the reviewer: refused, and the sale stays held.
    assert_eq!(
        refused(accept(&shop.manager_in, old.sale_id).await),
        "stock_decision_required"
    );
    assert_eq!(held_status(shop.org, old.sale_id).await, "held");
    assert_eq!(on_hand(shop.org, shop.soda).await, 50);

    // The count did include the two sodas: they are not taken out again, and
    // who decided so is kept.
    succeeded(accept_with(&shop.manager_in, old.sale_id, Some(db::StockDecision::Skip)).await);
    assert_eq!(held_status(shop.org, old.sale_id).await, "accepted");
    assert_eq!(on_hand(shop.org, shop.soda).await, 50);
    assert_eq!(count("stock_skips", shop.org).await, 1);
    let decided_by: Option<Uuid> =
        sqlx::query_scalar("SELECT decided_by_user_id FROM retail.stock_skips WHERE sale_id = $1")
            .bind(old.sale_id)
            .fetch_one(&mut superuser().await)
            .await
            .unwrap();
    assert_eq!(decided_by, Some(shop.manager.user_id));
}

#[tokio::test]
async fn v17_a_reviewer_who_says_the_count_missed_the_sale_takes_its_units_out() {
    let (shop, old) = held_then_counted(444).await;
    succeeded(
        accept_with(
            &shop.manager_in,
            old.sale_id,
            Some(db::StockDecision::Deduct),
        )
        .await,
    );
    assert_eq!(on_hand(shop.org, shop.soda).await, 48);
    assert_eq!(count("stock_skips", shop.org).await, 0);
}

#[tokio::test]
async fn v17_a_stock_decision_is_asked_only_when_a_count_came_after_the_sale() {
    let shop = offline_shop(448).await;
    // Tracked from before the sale was made: no count can hold it.
    succeeded(
        db::start_stock_tracking(&pool().await, &shop.owner, key(), "req", shop.soda, 50).await,
    );
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    let changed = at_price(&shop, 0, 1, 1_400).await;
    hold(&shop, &changed).await;
    succeeded(accept(&shop.manager_in, changed.sale_id).await);
    assert_eq!(on_hand(shop.org, shop.soda).await, 48);
    assert_eq!(count("stock_skips", shop.org).await, 0);
}

#[tokio::test]
async fn v17_a_resolution_that_completes_a_sale_also_needs_the_stock_decision() {
    let shop = offline_shop(452).await;
    succeeded(
        db::start_stock_tracking(&pool().await, &shop.owner, key(), "req", shop.soda, 50).await,
    );
    let sale = two_sodas(&shop, 60_000, 1).await;
    online_open(&shop, sale.sale_id, &[(shop.soda, 2)]).await;
    let held = hold(&shop, &sale).await;
    assert_eq!(
        held["reasons"],
        json!(["sale_exists", "stock_count_unclear"])
    );
    assert_eq!(
        refused(
            resolve(
                &shop.manager_in,
                sale.sale_id,
                db::Resolution::Reconcile,
                "same"
            )
            .await
        ),
        "stock_decision_required"
    );
    // A duplicate completes nothing, so it needs no stock decision.
    let paid = two_sodas(&shop, 120_000, 2).await;
    online_paid(&shop, paid.sale_id, &[(shop.soda, 2)], 3_000).await;
    hold(&shop, &paid).await;
    succeeded(
        resolve(
            &shop.manager_in,
            paid.sale_id,
            db::Resolution::Duplicate,
            "dup",
        )
        .await,
    );

    succeeded(
        resolve_with(
            &shop.manager_in,
            sale.sale_id,
            db::Resolution::Reconcile,
            "same",
            Some(db::StockDecision::Skip),
        )
        .await,
    );
    assert_eq!(count("stock_skips", shop.org).await, 1);
}

#[tokio::test]
async fn v17_an_online_sale_cannot_take_the_id_of_a_held_offline_sale() {
    let shop = offline_shop(350).await;
    // Made a minute ago, so its id is fresh enough for an online sale, and
    // held for its price.
    let sale = at_price(&shop, 60_000, 1, 1_400).await;
    hold(&shop, &sale).await;
    let online = db::create_sale(
        &pool().await,
        &shop.cashier,
        "req",
        sale.sale_id,
        &[db::SaleLineRequest {
            product_id: shop.soda,
            quantity: 2,
        }],
    )
    .await;
    assert_eq!(refused(online), "sale_exists");
    assert_eq!(count("pos_sales", shop.org).await, 0);
}

// ---- sale_exists resolution (V17; Mwapsam, 26 Dec 2026) --------------------

async fn resolve(
    who: &SignedIn,
    sale: Uuid,
    resolution: db::Resolution,
    reason: &str,
) -> Result<Completed, CommandError> {
    resolve_with(who, sale, resolution, reason, None).await
}

async fn resolve_with(
    who: &SignedIn,
    sale: Uuid,
    resolution: db::Resolution,
    reason: &str,
    stock: Option<db::StockDecision>,
) -> Result<Completed, CommandError> {
    db::resolve_held_sale(
        &pool().await,
        who,
        confirmed(who, "resolve_held_sale").await,
        "req-resolve",
        sale,
        db::Resolve {
            resolution,
            reason,
            stock,
            made_by: None,
        },
    )
    .await
}

/// An online sale with this id and these lines, created and left open.
async fn online_open(shop: &Shop, sale: Uuid, lines: &[(Uuid, u32)]) {
    let lines: Vec<_> = lines
        .iter()
        .map(|&(product_id, quantity)| db::SaleLineRequest {
            product_id,
            quantity,
        })
        .collect();
    succeeded(db::create_sale(&pool().await, &shop.cashier, "req", sale, &lines).await);
}

/// The same, paid in full by cash.
async fn online_paid(shop: &Shop, sale: Uuid, lines: &[(Uuid, u32)], total: i64) {
    online_open(shop, sale, lines).await;
    let figures = ClientFigures {
        payable: k(total),
        cash_received: k(total),
        change: k(0),
    };
    succeeded(db::tender_sale(&pool().await, &shop.cashier, key(), "req", sale, figures).await);
}

/// `(resolution, resolved_sale_id)` of a held sale.
async fn resolution_of(
    org: scanpay_types::OrganizationId,
    sale: Uuid,
) -> (Option<String>, Option<Uuid>) {
    sqlx::query_as(
        "SELECT resolution, resolved_sale_id FROM retail.held_sales \
         WHERE organization_id = $1 AND sale_id = $2",
    )
    .bind(org.as_uuid())
    .bind(sale)
    .fetch_one(&mut superuser().await)
    .await
    .unwrap()
}

async fn cash_in(org: scanpay_types::OrganizationId) -> i64 {
    sqlx::query_scalar(
        "SELECT coalesce(sum(amount_minor), 0)::bigint FROM retail.cash_movements \
         WHERE organization_id = $1 AND kind = 'sale_in'",
    )
    .bind(org.as_uuid())
    .fetch_one(&mut superuser().await)
    .await
    .unwrap()
}

async fn track_soda(shop: &Shop, count: i64) {
    succeeded(
        db::start_stock_tracking(&pool().await, &shop.owner, key(), "req", shop.soda, count).await,
    );
}

#[tokio::test]
async fn v17_the_same_open_sale_is_reconciled_once_with_the_device_cash() {
    let shop = offline_shop(380).await;
    track_soda(&shop, 10).await;
    let sale = two_sodas(&shop, 0, 1).await;
    online_open(&shop, sale.sale_id, &[(shop.soda, 2)]).await;
    hold(&shop, &sale).await;

    assert_eq!(
        refused(
            resolve(
                &shop.manager_in,
                sale.sale_id,
                db::Resolution::Reconcile,
                " "
            )
            .await
        ),
        "reason_required"
    );
    let done = succeeded(
        resolve(
            &shop.manager_in,
            sale.sale_id,
            db::Resolution::Reconcile,
            "same sale, lost reply",
        )
        .await,
    );
    assert_eq!(done["resolution"], "reconciled");
    assert_eq!(uuid(&done, "sale_id"), sale.sale_id);

    // One sale, completed, one tender with the device's cash, once.
    assert_eq!(count("pos_sales", shop.org).await, 1);
    assert_eq!(count("tenders", shop.org).await, 1);
    assert_eq!(count("offline_sales", shop.org).await, 1);
    assert_eq!(cash_in(shop.org).await, 5_000);
    assert_eq!(on_hand(shop.org, shop.soda).await, 8, "two sodas, once");
    assert_eq!(held_status(shop.org, sale.sale_id).await, "accepted");
    assert_eq!(
        resolution_of(shop.org, sale.sale_id).await,
        (Some("reconciled".into()), Some(sale.sale_id))
    );
    // Nothing is decided twice.
    assert_eq!(
        refused(
            resolve(
                &shop.owner,
                sale.sale_id,
                db::Resolution::Reconcile,
                "again"
            )
            .await
        ),
        "held_sale_not_open"
    );
    assert_eq!(count("tenders", shop.org).await, 1);
    assert_eq!(cash_in(shop.org).await, 5_000);
}

#[tokio::test]
async fn v17_a_retry_of_a_resolution_replays_and_records_nothing_twice() {
    let shop = offline_shop(384).await;
    let sale = two_sodas(&shop, 60_000, 1).await;
    online_open(&shop, sale.sale_id, &[(shop.soda, 2)]).await;
    hold(&shop, &sale).await;
    let retry_key = confirmed(&shop.manager_in, "resolve_held_sale").await;
    let go = || async {
        db::resolve_held_sale(
            &pool().await,
            &shop.manager_in,
            retry_key,
            "req",
            sale.sale_id,
            db::Resolve {
                resolution: db::Resolution::Reconcile,
                reason: "same sale",
                stock: None,
                made_by: None,
            },
        )
        .await
    };
    let first = succeeded(go().await);
    assert_eq!(succeeded(go().await), first);
    assert_eq!(count("tenders", shop.org).await, 1);
    assert_eq!(cash_in(shop.org).await, 5_000);
}

#[tokio::test]
async fn v17_a_paid_online_sale_is_closed_as_a_duplicate_never_voided_or_doubled() {
    let shop = offline_shop(388).await;
    track_soda(&shop, 10).await;
    let sale = two_sodas(&shop, 0, 1).await;
    online_paid(&shop, sale.sale_id, &[(shop.soda, 2)], 3_000).await;
    let before_cash = cash_in(shop.org).await;
    let stock_before = on_hand(shop.org, shop.soda).await;
    hold(&shop, &sale).await;

    let done = succeeded(
        resolve(
            &shop.manager_in,
            sale.sale_id,
            db::Resolution::Duplicate,
            "the till already took this one",
        )
        .await,
    );
    assert_eq!(done["resolution"], "duplicate");
    assert_eq!(held_status(shop.org, sale.sale_id).await, "rejected");
    assert_eq!(
        resolution_of(shop.org, sale.sale_id).await,
        (Some("duplicate".into()), Some(sale.sale_id))
    );
    assert_eq!(count("pos_sales", shop.org).await, 1);
    assert_eq!(count("tenders", shop.org).await, 1);
    assert_eq!(cash_in(shop.org).await, before_cash, "no cash twice");
    assert_eq!(count("offline_sales", shop.org).await, 0);
    assert_eq!(
        on_hand(shop.org, shop.soda).await,
        stock_before,
        "no stock twice"
    );
    let state: String = sqlx::query_scalar("SELECT state FROM retail.pos_sales WHERE id = $1")
        .bind(sale.sale_id)
        .fetch_one(&mut superuser().await)
        .await
        .unwrap();
    assert_eq!(state, "completed", "the paid sale is never voided");
}

#[tokio::test]
async fn v17_a_duplicate_needs_a_paid_sale_and_a_reconcile_needs_an_open_one() {
    let shop = offline_shop(392).await;
    let open = two_sodas(&shop, 60_000, 1).await;
    online_open(&shop, open.sale_id, &[(shop.soda, 2)]).await;
    hold(&shop, &open).await;
    assert_eq!(
        refused(
            resolve(
                &shop.manager_in,
                open.sale_id,
                db::Resolution::Duplicate,
                "dup"
            )
            .await
        ),
        "existing_sale_not_completed"
    );

    let paid = two_sodas(&shop, 120_000, 2).await;
    online_paid(&shop, paid.sale_id, &[(shop.soda, 2)], 3_000).await;
    hold(&shop, &paid).await;
    assert_eq!(
        refused(
            resolve(
                &shop.manager_in,
                paid.sale_id,
                db::Resolution::Reconcile,
                "same"
            )
            .await
        ),
        "existing_sale_not_open"
    );
    assert_eq!(held_status(shop.org, open.sale_id).await, "held");
    assert_eq!(held_status(shop.org, paid.sale_id).await, "held");
}

#[tokio::test]
async fn v17_a_different_sale_is_not_reconciled_or_called_a_duplicate() {
    let shop = offline_shop(396).await;
    let sale = two_sodas(&shop, 60_000, 1).await;
    // The online sale holds one soda and one bread: not the device's sale.
    online_open(&shop, sale.sale_id, &[(shop.soda, 1), (shop.bread, 1)]).await;
    hold(&shop, &sale).await;
    assert_eq!(
        refused(
            resolve(
                &shop.manager_in,
                sale.sale_id,
                db::Resolution::Reconcile,
                "same?"
            )
            .await
        ),
        "not_same_transaction"
    );
    // A paid sale with other lines is no duplicate either.
    let paid = two_sodas(&shop, 120_000, 2).await;
    online_paid(&shop, paid.sale_id, &[(shop.bread, 1)], 2_500).await;
    hold(&shop, &paid).await;
    assert_eq!(
        refused(
            resolve(
                &shop.manager_in,
                paid.sale_id,
                db::Resolution::Duplicate,
                "same?"
            )
            .await
        ),
        "not_same_transaction"
    );
    assert_eq!(held_status(shop.org, paid.sale_id).await, "held");
    assert_eq!(held_status(shop.org, sale.sale_id).await, "held");
    assert_eq!(count("tenders", shop.org).await, 1, "only the paid sale's");
}

#[tokio::test]
async fn v17_a_different_sale_is_accepted_under_a_new_id_and_keeps_its_own() {
    let shop = offline_shop(400).await;
    track_soda(&shop, 10).await;
    let sale = two_sodas(&shop, 0, 1).await;
    online_open(&shop, sale.sale_id, &[(shop.soda, 1), (shop.bread, 1)]).await;
    hold(&shop, &sale).await;

    let done = succeeded(
        resolve(
            &shop.manager_in,
            sale.sale_id,
            db::Resolution::NewSale,
            "a different customer",
        )
        .await,
    );
    let new_id = uuid(&done, "sale_id");
    assert_ne!(new_id, sale.sale_id, "the sale gets a new id");
    assert_eq!(done["resolution"], "new_sale");
    assert_eq!(uuid(&done, "original_sale_id"), sale.sale_id);

    assert_eq!(count("pos_sales", shop.org).await, 2);
    // The online sale is untouched: still open, never voided.
    let online: String = sqlx::query_scalar("SELECT state FROM retail.pos_sales WHERE id = $1")
        .bind(sale.sale_id)
        .fetch_one(&mut superuser().await)
        .await
        .unwrap();
    assert_eq!(online, "open");
    // The held record keeps its id and links the new sale; the new sale
    // keeps the device's provisional reference.
    assert_eq!(held_status(shop.org, sale.sale_id).await, "accepted");
    assert_eq!(
        resolution_of(shop.org, sale.sale_id).await,
        (Some("new_sale".into()), Some(new_id))
    );
    let reference: String =
        sqlx::query_scalar("SELECT provisional_ref FROM retail.offline_sales WHERE sale_id = $1")
            .bind(new_id)
            .fetch_one(&mut superuser().await)
            .await
            .unwrap();
    assert_eq!(reference, sale.provisional_ref);
    assert_eq!(cash_in(shop.org).await, 5_000);
    assert_eq!(on_hand(shop.org, shop.soda).await, 8);
}

#[tokio::test]
async fn v17_only_a_sale_exists_hold_is_resolved_by_a_reviewer_who_did_not_sync_it() {
    let shop = offline_shop(404).await;
    // A hold for another reason is accepted or rejected, not resolved.
    let old = two_sodas(&shop, 80 * 3_600_000, 1).await;
    hold(&shop, &old).await;
    assert_eq!(
        refused(resolve(&shop.manager_in, old.sale_id, db::Resolution::NewSale, "x").await),
        "not_a_collision"
    );
    assert_eq!(
        refused(
            resolve(
                &shop.manager_in,
                Uuid::now_v7(),
                db::Resolution::NewSale,
                "x"
            )
            .await
        ),
        "held_sale_not_found"
    );
    let cashier_member = signed_in(&pool().await, &shop.cashier_user, shop.org).await;
    let sale = two_sodas(&shop, 60_000, 2).await;
    online_open(&shop, sale.sale_id, &[(shop.soda, 2)]).await;
    hold(&shop, &sale).await;
    assert_eq!(
        refused(
            resolve(
                &cashier_member,
                sale.sale_id,
                db::Resolution::Reconcile,
                "x"
            )
            .await
        ),
        "not_permitted"
    );
}

#[tokio::test]
async fn v17_two_reviewers_resolving_at_once_decide_it_once() {
    let shop = offline_shop(408).await;
    let sale = two_sodas(&shop, 60_000, 1).await;
    online_open(&shop, sale.sale_id, &[(shop.soda, 2)]).await;
    hold(&shop, &sale).await;
    let (a, b) = tokio::join!(
        resolve(
            &shop.manager_in,
            sale.sale_id,
            db::Resolution::Reconcile,
            "same"
        ),
        resolve(
            &shop.owner,
            sale.sale_id,
            db::Resolution::NewSale,
            "different"
        ),
    );
    let (mut won, mut lost) = (0, vec![]);
    for result in [a, b] {
        match result.map(|c| c.outcome) {
            Ok(scanpay_tx::Outcome::Succeeded(_)) => won += 1,
            Ok(scanpay_tx::Outcome::Refused(code)) => lost.push(code),
            other => panic!("unexpected {other:?}"),
        }
    }
    assert_eq!(won, 1, "exactly one resolution stands");
    assert_eq!(lost, vec!["held_sale_not_open".to_owned()]);
    assert_eq!(count("tenders", shop.org).await, 1);
    assert_eq!(cash_in(shop.org).await, 5_000);
    assert!(count("pos_sales", shop.org).await <= 2);
}

/// A decision's status, reject reason, resolution, resolved sale and the
/// SQLSTATE the table must answer with.
type Row = (
    &'static str,
    Option<&'static str>,
    &'static str,
    Option<Uuid>,
    &'static str,
);

#[tokio::test]
async fn v17_a_resolution_matches_its_status_and_names_a_sale_of_the_organization() {
    let shop = offline_shop(412).await;
    let other = offline_shop(416).await;
    let held = two_sodas(&shop, 80 * HOUR_MS, 1).await;
    hold(&shop, &held).await;
    let own_sale = sell(&shop, &[(shop.soda, 1)], 1_500).await;
    let others_sale = sell(&other, &[(other.soda, 1)], 1_500).await;

    // (status, reject_reason, resolution, resolved sale) the table must refuse.
    let refused_rows: [Row; 4] = [
        ("accepted", None, "new_sale", None, "23514"),
        ("accepted", None, "duplicate", Some(own_sale), "23514"),
        ("rejected", Some("x"), "reconciled", Some(own_sale), "23514"),
        ("accepted", None, "new_sale", Some(others_sale), "23503"),
    ];
    for (status, reject_reason, resolution, resolved, expected) in refused_rows {
        let result = sqlx::query(
            "UPDATE retail.held_sales SET status = $2, resolved_by_user_id = $3, \
             resolved_at = clock_timestamp(), reject_reason = $4, resolution = $5, \
             resolved_sale_id = $6, version = version + 1 \
             WHERE organization_id = $1 AND sale_id = $7",
        )
        .bind(shop.org.as_uuid())
        .bind(status)
        .bind(shop.manager.user_id)
        .bind(reject_reason)
        .bind(resolution)
        .bind(resolved)
        .bind(held.sale_id)
        .execute(&mut superuser().await)
        .await;
        let err = result.expect_err("the table must refuse it");
        assert_eq!(
            err.as_database_error().and_then(|e| e.code()).as_deref(),
            Some(expected),
            "{status} {resolution}: {err}"
        );
    }
    assert_eq!(held_status(shop.org, held.sale_id).await, "held");
}

#[tokio::test]
async fn pos23_a_held_sale_is_found_by_its_provisional_reference_whatever_its_status() {
    let shop = offline_shop(464).await;
    let first = at_price(&shop, HOUR_MS, 1, 1_400).await;
    let second = at_price(&shop, HOUR_MS / 2, 2, 1_400).await;
    hold(&shop, &first).await;
    hold(&shop, &second).await;
    succeeded(reject(&shop.manager_in, second.sale_id, "not ours").await);

    let find = |reference: String| {
        let manager = shop.manager_in.clone();
        async move {
            db::list_held_sales(
                &pool().await,
                db::SaleReader::Member(&manager),
                None,
                None,
                50,
                Some(&reference),
            )
            .await
            .unwrap()
        }
    };
    let found = find(first.provisional_ref.clone()).await;
    assert_eq!(found.held.len(), 1);
    assert_eq!(uuid(&found.held[0], "sale_id"), first.sale_id);
    assert_eq!(found.held[0]["status"], "held");
    let rejected = find(second.provisional_ref.clone()).await;
    assert_eq!(rejected.held.len(), 1);
    assert_eq!(rejected.held[0]["status"], "rejected");
    assert!(find("P-NOSUCH-000009".into()).await.held.is_empty());
    let all = db::list_held_sales(
        &pool().await,
        db::SaleReader::Member(&shop.manager_in),
        None,
        None,
        50,
        None,
    )
    .await
    .unwrap();
    assert_eq!(all.held.len(), 2);
}

/// Lock order (retail's TX-6): an ordinary tender holds the till and, last,
/// the stock levels. Accepting must take the till before it looks at the
/// levels, or the two wait on each other and PostgreSQL aborts one (40P01).
#[tokio::test]
async fn v17_accepting_a_sale_takes_the_till_before_the_stock_levels() {
    let (shop, old) = held_then_counted(470).await;
    let till: Uuid = sqlx::query_scalar("SELECT till_id FROM retail.till_sessions WHERE id = $1")
        .bind(shop.till_session)
        .fetch_one(&mut superuser().await)
        .await
        .unwrap();

    // A tender in flight on this till: it holds the till row.
    let mut admin = superuser().await;
    let mut tender = admin.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM retail.tills WHERE id = $1 FOR UPDATE")
        .bind(till)
        .execute(&mut *tender)
        .await
        .unwrap();
    let accepting = {
        let (reviewer, sale) = (shop.manager_in.clone(), old.sale_id);
        let pool = pool().await;
        let accept_key = confirmed(&reviewer, "accept_held_sale").await;
        tokio::spawn(async move {
            db::accept_held_sale(
                &pool,
                &reviewer,
                accept_key,
                "req-review",
                sale,
                Some(db::StockDecision::Skip),
                None,
            )
            .await
        })
    };
    tokio::time::sleep(std::time::Duration::from_millis(2_500)).await;

    // The tender now wants the levels: the accept must not be holding them.
    sqlx::query("SET LOCAL lock_timeout = '3s'")
        .execute(&mut *tender)
        .await
        .unwrap();
    sqlx::query(
        "SELECT 1 FROM retail.stock_levels WHERE organization_id = $1 AND product_id = $2 \
         FOR UPDATE",
    )
    .bind(shop.org.as_uuid())
    .bind(shop.soda)
    .execute(&mut *tender)
    .await
    .expect("the accept waits for the till without holding the stock levels");
    tender.commit().await.unwrap();
    succeeded(accepting.await.unwrap());
}

/// The latest audited reason for `action` on held sale `sale`.
async fn audited_reason(action: &str, sale: Uuid) -> Option<String> {
    sqlx::query_scalar(
        "SELECT reason FROM shared.audit_records WHERE action = $1 AND target_id = $2 \
         ORDER BY occurred_at DESC LIMIT 1",
    )
    .bind(action)
    .bind(sale)
    .fetch_one(&mut superuser().await)
    .await
    .unwrap()
}

/// A sale of two sodas at 14 kwacha (the catalogue says 15), made an hour ago
/// at `cashier`'s till, so it is held for its changed price.
async fn held_at(cashier: &scanpay_tx::Cashier, till: Uuid, soda: Uuid, counter: u32) -> Uuid {
    let made = now_ms().await - HOUR_MS;
    let code: String = sqlx::query_scalar("SELECT code FROM retail.tills WHERE id = $1")
        .bind(till)
        .fetch_one(&mut superuser().await)
        .await
        .unwrap();
    let sale = OfflineSale {
        sale_id: id_at(made),
        lines: vec![scanpay_retail::db::OfflineLine {
            product_id: soda,
            quantity: 2,
            unit_price_minor: 1_400,
        }],
        made_at_ms: made,
        provisional_ref: format!("P-{code}-{counter:06}"),
        figures: ClientFigures {
            payable: k(2_800),
            cash_received: k(2_800),
            change: k(0),
        },
        till_session_id: None,
    };
    let held = succeeded(db::sync_sale(&pool().await, cashier, "req", &sale).await);
    assert_eq!(held["status"], "held_for_review", "{held}");
    sale.sale_id
}

#[tokio::test]
async fn pos22_a_sole_member_reviews_their_own_held_sales_and_only_while_alone() {
    // A solo Owner (decided by Mwapsam 27 Dec 2026) syncs at their own till.
    // A suspended member is not someone who could review it.
    let options = options().await;
    let owner = user(480).await;
    let org = scanpay_tx::testing::seed_organization(&options, owner.user_id, "active").await;
    let suspended = user(481).await;
    scanpay_tx::testing::seed_member(&options, org, suspended.user_id, "manager", "suspended")
        .await;
    let till = scanpay_tx::testing::seed_till(&options, org).await;
    let soda = product(org, "Soda", 1_500).await;
    let at = at_till(&pool().await, &owner, org, till).await;
    succeeded(db::open_till_session(&pool().await, &at, key(), "req", till, k(1_000)).await);
    backdate_open_sessions(org).await;
    let owner_in = signed_in(&pool().await, &owner, org).await;

    let first = held_at(&at, till, soda, 1).await;
    let accepted = succeeded(accept(&owner_in, first).await);
    assert_eq!(accepted["state"], "completed", "{accepted}");
    assert_eq!(
        audited_reason("accept_held_sale", first).await.as_deref(),
        Some("self-reviewed: sole active member")
    );
    let second = held_at(&at, till, soda, 2).await;
    succeeded(reject(&owner_in, second, "never sold").await);
    assert_eq!(
        audited_reason("reject_held_sale", second).await.as_deref(),
        Some("self-reviewed: sole active member")
    );
    let report = async |who: &SignedIn, after, limit| {
        let period = recent().await;
        db::self_reviewed_sales_report(&pool().await, who, period, None, after, limit).await
    };
    let page = report(&owner_in, None, 1).await.unwrap();
    assert_eq!(page.next_cursor, Some(second));
    assert_eq!(page.rows[0]["sale_id"], json!(second));
    assert_eq!(page.rows[0]["outcome"], "rejected");
    assert_eq!(page.rows[0]["reject_reason"], "never sold");
    let page = report(&owner_in, page.next_cursor, 1).await.unwrap();
    assert_eq!((page.rows.len(), page.next_cursor), (1, None));
    let row = &page.rows[0];
    assert_eq!(row["sale_id"], json!(first));
    assert_eq!(
        (&row["kind"], &row["outcome"]),
        (&json!("sale"), &json!("accepted"))
    );
    assert_eq!(row["reviewed_by_user_id"], json!(owner.user_id));
    assert_eq!(row["reject_reason"], Value::Null);

    // A second active member brings the two-person rule back.
    let manager = member(org, 482, "manager").await;
    let third = held_at(&at, till, soda, 3).await;
    assert_eq!(refused(accept(&owner_in, third).await), "self_review");
    assert_eq!(
        refused(reject(&owner_in, third, "mine").await),
        "self_review"
    );

    // One that someone else decided is never in the list.
    let manager = signed_in(&pool().await, &manager, org).await;
    succeeded(reject(&manager, third, "checked with the owner").await);
    let page = report(&manager, None, 50).await.unwrap();
    let ids: Vec<&Value> = page.rows.iter().map(|r| &r["sale_id"]).collect();
    assert_eq!(ids, [&json!(second), &json!(first)]);
    let cashier = member(org, 483, "cashier").await;
    let cashier = signed_in(&pool().await, &cashier, org).await;
    assert!(matches!(
        report(&cashier, None, 50).await,
        Err(CommandError::Refused("not_permitted"))
    ));
    let other = offline_shop(484).await;
    let theirs = report(&other.owner, None, 50).await.unwrap();
    assert!(theirs.rows.is_empty(), "another organization's");
}

// ---------------------------------------------------------------------------
// Slice 2f (decided 27 Dec 2026 and 1 Jan 2027): a sale names the till
// session it was made in, and a till isn't closed while its cashier's own
// sales wait.
// ---------------------------------------------------------------------------

/// The sale as made in `session`, as the app says.
fn made_in(mut sale: OfflineSale, session: Uuid) -> OfflineSale {
    sale.till_session_id = Some(session);
    sale
}

async fn sync_as(who: &scanpay_tx::Cashier, sale: &OfflineSale) -> Value {
    succeeded(db::sync_sale(&pool().await, who, "req", sale).await)
}

/// The sale's row in the review queue.
async fn queued(shop: &Shop, sale: Uuid) -> Value {
    let page = db::list_held_sales(
        &pool().await,
        db::SaleReader::Member(&shop.manager_in),
        None,
        None,
        50,
        None,
    )
    .await;
    let held = page.unwrap().held;
    let row = held.into_iter().find(|h| h["sale_id"] == sale.to_string());
    row.unwrap()
}

async fn count_till(
    who: &scanpay_tx::Cashier,
    session: Uuid,
    counted: i64,
) -> Result<Completed, CommandError> {
    db::close_till_session(&pool().await, who, key(), "req", session, k(counted)).await
}

/// Ann sold 40 minutes ago, in her session; the device's clock is 30 minutes
/// fast, which puts the sale in Ben's. Ben uploads it: not his.
#[tokio::test]
async fn accountability_a_fast_clock_never_moves_a_sale_into_the_next_cashiers_session() {
    let shop = offline_shop(2000).await;
    let sale = two_sodas(&shop, 10 * MINUTE_MS, 1).await;
    let (ben, his) = handed_over(&shop, 2009, 25, 20).await;
    let sale = made_in(sale, shop.till_session);
    let held = sync_as(&ben, &sale).await;
    assert_eq!(held["reasons"], json!(["made_by_unverified"]), "{held}");
    assert_eq!(expected_in(his).await, 1_000, "never on Ben's");
    // Nobody is taken to have made it, and the last cashier can be named.
    assert_eq!(
        refused(accept(&shop.manager_in, sale.sale_id).await),
        "maker_unclear"
    );
    let ann = shop.cashier.user_id();
    assert_eq!(
        refused(accept_by(&shop.manager_in, sale.sale_id, ann).await),
        "session_not_makers"
    );
    close(&shop, &ben, his, 1_000).await;
    let hers = open(&shop.cashier, 2_000).await;
    let done = succeeded(accept_by(&shop.manager_in, sale.sale_id, ann).await);
    assert_eq!(uuid(&done, "till_session_id"), hers);
    assert_eq!(done["review_flags"], json!(["made_by_unverified"]));
}

/// Even one possible maker isn't taken to have made a sale whose session
/// didn't check out.
#[tokio::test]
async fn accountability_an_unverified_sale_is_nobodys_until_the_reviewer_says() {
    let shop = offline_shop(2010).await;
    let sale = made_in(two_sodas(&shop, HOUR_MS, 1).await, Uuid::now_v7());
    let held = hold(&shop, &sale).await;
    assert_eq!(held["reasons"], json!(["made_by_unverified"]));
    let ann = shop.cashier.user_id();
    let row = queued(&shop, sale.sale_id).await;
    assert_eq!(row["possible_maker_user_ids"], json!([ann]));
    assert_eq!(row["maker_user_id"], Value::Null);
    assert_eq!(row["till_session_id"], Value::Null);
    assert_eq!(
        refused(accept(&shop.manager_in, sale.sale_id).await),
        "maker_unclear"
    );
    let done = succeeded(accept_by(&shop.manager_in, sale.sale_id, ann).await);
    assert_eq!(uuid(&done, "till_session_id"), shop.till_session);
}

/// Another till's session, another organization's and an unknown one are
/// answered alike; so is the till's own when the sale's time isn't in it.
#[tokio::test]
async fn accountability_a_session_that_does_not_check_out_holds_the_sale() {
    let shop = offline_shop(2020).await;
    let stranger = offline_shop(2030).await;
    let mut sales = vec![];
    for (counter, minutes) in [(1, 60), (2, 60), (3, 60), (4, 71), (5, 69)] {
        sales.push(two_sodas(&shop, minutes * MINUTE_MS, counter).await);
    }
    let (_, _, there) = second_branch(&shop, 2029).await;
    let other_till = db::current_till_session(&pool().await, &there.cashier).await;
    let other_till = other_till.unwrap().unwrap().till_session_id;
    let mut answers = vec![];
    for (n, session) in [Uuid::now_v7(), stranger.till_session, other_till]
        .into_iter()
        .enumerate()
    {
        let sale = made_in(sales[n].clone(), session);
        let mut held = hold(&shop, &sale).await;
        for own in ["sale_id", "provisional_reference", "made_at_ms"] {
            held.as_object_mut().unwrap().remove(own);
        }
        answers.push(held);
    }
    assert_eq!(answers[0]["reasons"], json!(["made_by_unverified"]));
    assert!(answers.iter().all(|a| *a == answers[0]), "{answers:?}");

    set_times(shop.till_session, 60, None).await;
    let early = made_in(sales[3].clone(), shop.till_session);
    assert_eq!(
        hold(&shop, &early).await["reasons"],
        json!(["made_by_unverified"])
    );
    // A clock up to 10 minutes out is allowed for.
    let near = made_in(sales[4].clone(), shop.till_session);
    let done = succeeded(sync(&shop, &near).await);
    assert_eq!(uuid(&done, "till_session_id"), shop.till_session);
}

/// A session that is closed, being counted, or someone else's takes no sale,
/// but still says who made it.
#[tokio::test]
async fn accountability_the_session_named_says_who_made_the_sale() {
    let shop = offline_shop(2040).await;
    let ann = shop.cashier.user_id();
    let sale = two_sodas(&shop, 30 * MINUTE_MS, 1).await;
    let (ben, his) = handed_over(&shop, 2049, 25, 20).await;
    let sale = made_in(sale, shop.till_session);
    let held = sync_as(&ben, &sale).await;
    assert_eq!(held["reasons"], json!(["session_closed"]));
    let row = queued(&shop, sale.sale_id).await;
    assert_eq!(row["till_session_id"], json!(shop.till_session));
    assert_eq!(row["maker_user_id"], json!(ann));
    // Ben uploaded it, so he may have made it: the claim is no proof.
    let possible = possible_makers(&shop, sale.sale_id).await;
    assert!(
        possible.contains(&ben.user_id().to_string()),
        "{possible:?}"
    );
    assert!(possible.contains(&ann.to_string()), "{possible:?}");
    // No maker_unclear: it is Ann's, and waits for her.
    assert_eq!(
        refused(accept(&shop.manager_in, sale.sale_id).await),
        "session_not_makers"
    );

    // Ben's own session, while it is counted.
    let counted = made_in(two_sodas(&shop, 15 * MINUTE_MS, 2).await, his);
    assert_eq!(
        succeeded(count_till(&ben, his, 999).await)["state"],
        "counting"
    );
    let held = sync_as(&ben, &counted).await;
    assert_eq!(held["reasons"], json!(["session_closed"]));
    assert_eq!(
        queued(&shop, counted.sale_id).await["maker_user_id"],
        json!(ben.user_id())
    );
    close(&shop, &ben, his, 1_000).await;
    let hers = open(&shop.cashier, 2_000).await;
    let done = succeeded(accept(&shop.manager_in, sale.sale_id).await);
    assert_eq!(uuid(&done, "till_session_id"), hers);
    assert_eq!(uuid(&done, "created_by_user_id"), ann);
}

/// The reviewer can still say someone else made it, and the audit keeps whom;
/// one who uploaded a sale, or may have made it, still decides nothing.
#[tokio::test]
async fn accountability_a_named_session_is_a_claim_the_reviewer_can_overrule() {
    let shop = offline_shop(2050).await;
    let till = shop.cashier.till_id();
    let takeover = at_till(&pool().await, &shop.manager, shop.org, till).await;
    let sale = made_in(at_price(&shop, HOUR_MS, 1, 1_400).await, shop.till_session);
    let held = sync_as(&takeover, &sale).await;
    assert_eq!(held["reasons"], json!(["price_changed", "session_closed"]));
    assert_eq!(
        refused(accept(&shop.manager_in, sale.sale_id).await),
        "self_review"
    );
    let manager = takeover.user_id();
    assert_eq!(
        refused(accept_by(&shop.owner, sale.sale_id, manager).await),
        "session_not_makers"
    );
    // Ann's session takes it only as Ann's.
    let done = succeeded(accept(&shop.owner, sale.sale_id).await);
    assert_eq!(uuid(&done, "created_by_user_id"), shop.cashier.user_id());

    // Overruled, it goes on the session of whom the reviewer names.
    let second = made_in(at_price(&shop, HOUR_MS, 2, 1_400).await, shop.till_session);
    close(&shop, &shop.cashier, shop.till_session, 12_800).await;
    sync_as(&takeover, &second).await;
    let theirs = open(&takeover, 500).await;
    let done = succeeded(accept_by(&shop.owner, second.sale_id, manager).await);
    assert_eq!(uuid(&done, "till_session_id"), theirs);
    let reason = audited_reason("accept_held_sale", second.sale_id).await;
    assert!(reason.unwrap().contains(&manager.to_string()));
}

/// The id of the session is part of the sale: a retry replays, and the same
/// sale with another session, or none, is a different request.
#[tokio::test]
async fn v17_a_retry_names_the_same_session() {
    let shop = offline_shop(2060).await;
    let sale = made_in(two_sodas(&shop, HOUR_MS, 1).await, shop.till_session);
    let first = succeeded(sync(&shop, &sale).await);
    assert_eq!(first["state"], "completed", "{first}");
    assert_eq!(succeeded(sync(&shop, &sale).await), first);
    for other in [None, Some(Uuid::now_v7())] {
        let mut changed = sale.clone();
        changed.till_session_id = other;
        assert!(matches!(
            sync(&shop, &changed).await,
            Err(CommandError::IdempotencyConflict)
        ));
    }
}

/// A cashier's own waiting sale is decided before their till is closed,
/// whether it names its session or (an older app) has one possible maker.
#[tokio::test]
async fn accountability_a_till_is_not_closed_while_its_cashiers_own_sales_wait() {
    for (n, named) in [(2070, true), (2080, false)] {
        let shop = offline_shop(n).await;
        let mut waiting = at_price(&shop, HOUR_MS, 1, 1_400).await;
        let mut second = at_price(&shop, HOUR_MS, 2, 1_400).await;
        if named {
            waiting = made_in(waiting, shop.till_session);
            second = made_in(second, shop.till_session);
        }
        hold(&shop, &waiting).await;
        hold(&shop, &second).await;
        let (key, pool) = (key(), pool().await);
        let close =
            || db::close_till_session(&pool, &shop.cashier, key, "req", shop.till_session, k(1));
        assert_eq!(refused(close().await), "held_sales_remain");
        assert_eq!(refused(close().await), "held_sales_remain", "stored");
        // Whoever closes it: the sale is its opener's.
        let till = shop.cashier.till_id();
        let takeover = at_till(&pool, &shop.manager, shop.org, till).await;
        assert_eq!(
            refused(count_till(&takeover, shop.till_session, 10_000).await),
            "held_sales_remain"
        );
        succeeded(accept(&shop.manager_in, waiting.sale_id).await);
        assert_eq!(
            refused(count_till(&shop.cashier, shop.till_session, 12_800).await),
            "held_sales_remain",
            "one still waits"
        );
        succeeded(reject(&shop.manager_in, second.sale_id, "not a sale").await);
        let done = succeeded(count_till(&shop.cashier, shop.till_session, 12_800).await);
        assert_eq!(done["state"], "closed");
    }
}

/// Only the cashier's own sales stop their close: not another's, not one
/// whose maker is unclear, not one from a branch the till has left.
#[tokio::test]
async fn accountability_another_cashiers_waiting_sale_never_stops_a_close() {
    let shop = offline_shop(2090).await;
    let hers = made_in(at_price(&shop, HOUR_MS, 1, 1_400).await, shop.till_session);
    let unclear = at_price(&shop, HOUR_MS, 2, 1_400).await;
    let (ben, his) = handed_over(&shop, 2099, 25, 20).await;
    sync_as(&ben, &unclear).await;
    close(&shop, &ben, his, 1_000).await;
    let again = open(&shop.cashier, 1_000).await;
    close(&shop, &shop.cashier, again, 1_000).await;
    let held = succeeded(sync(&shop, &hers).await);
    assert_eq!(held["reasons"], json!(["price_changed", "session_closed"]));

    // Ann's own sale, but the till has moved: it can't go on this session.
    let (_, second, _) = second_branch(&shop, 2098).await;
    let pool = pool().await;
    let till = shop.cashier.till_id();
    succeeded(db::move_till(&pool, &shop.owner, key(), "req", till, second).await);
    let there = open(&shop.cashier, 1_000).await;
    assert_eq!(
        refused(accept(&shop.manager_in, hers.sale_id).await),
        "till_in_another_branch"
    );
    close(&shop, &shop.cashier, there, 1_000).await;
}

/// A count already under way takes no sale, so a sale that comes in during
/// it never keeps the cashier from counting again.
#[tokio::test]
async fn accountability_a_recount_is_never_stopped_by_a_waiting_sale() {
    let shop = offline_shop(2100).await;
    assert_eq!(
        succeeded(count_till(&shop.cashier, shop.till_session, 9_999).await)["state"],
        "counting"
    );
    let sale = made_in(two_sodas(&shop, HOUR_MS, 1).await, shop.till_session);
    hold(&shop, &sale).await;
    close(&shop, &shop.cashier, shop.till_session, 10_000).await;
}

/// A close and an upload at the same moment: either the sale is on the
/// session and counted, or it waits; a session is never closed with its own
/// sale waiting that came before the close.
#[tokio::test]
async fn accountability_a_close_and_an_upload_at_once_never_lose_a_sale() {
    for n in 0..6 {
        let shop = offline_shop(2110 + 10 * n).await;
        // Held for its price, so the upload puts nothing on the session.
        let sale = made_in(at_price(&shop, HOUR_MS, 1, 1_400).await, shop.till_session);
        let (held, closed) = tokio::join!(sync(&shop, &sale), async {
            // Lets the upload come first in half of them.
            tokio::time::sleep(std::time::Duration::from_millis(40 * u64::from(n % 2))).await;
            count_till(&shop.cashier, shop.till_session, 10_000).await
        });
        let reasons = succeeded(held)["reasons"].clone();
        match closed.unwrap().outcome {
            scanpay_tx::Outcome::Succeeded(done) => {
                assert_eq!(done["state"], "closed");
                assert_eq!(
                    reasons,
                    json!(["price_changed", "session_closed"]),
                    "the close came first, and the upload saw it"
                );
            }
            scanpay_tx::Outcome::Refused(code) => {
                assert_eq!(code, "held_sales_remain");
                assert_eq!(reasons, json!(["price_changed"]));
            }
        }
    }
}
