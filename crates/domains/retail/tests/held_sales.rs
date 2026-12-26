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
use uuid::Uuid;

mod common;
use common::*;

async fn hold(shop: &Shop, sale: &OfflineSale) -> Value {
    let held = succeeded(sync(shop, sale).await);
    assert_eq!(held["status"], "held_for_review", "{held}");
    held
}

async fn accept(who: &SignedIn, sale: Uuid) -> Result<Completed, CommandError> {
    db::accept_held_sale(&pool().await, who, key(), "req-review", sale).await
}

async fn reject(who: &SignedIn, sale: Uuid, reason: &str) -> Result<Completed, CommandError> {
    db::reject_held_sale(&pool().await, who, key(), "req-review", sale, reason).await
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
        key(),
        "req",
        changed.sale_id,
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
    let k1 = key();
    let first = succeeded(
        db::accept_held_sale(&pool().await, &shop.manager_in, k1, "req", late.sale_id).await,
    );
    let replay = succeeded(
        db::accept_held_sale(&pool().await, &shop.manager_in, k1, "req", late.sale_id).await,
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
        db::list_held_sales(&pool().await, &cashier_in, None, None, 50).await,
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

    let all = db::list_held_sales(&pool().await, &shop.manager_in, None, None, 50)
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
    let open = db::list_held_sales(&pool().await, &shop.manager_in, Some("held"), None, 50)
        .await
        .unwrap();
    assert_eq!(open.held.len(), 1);
    assert_eq!(open.held[0]["sale_id"], b.sale_id.to_string());
    let page = db::list_held_sales(&pool().await, &shop.manager_in, None, None, 1)
        .await
        .unwrap();
    assert_eq!(page.held.len(), 1);
    assert_eq!(page.next_cursor, Some(a.sale_id));

    let theirs = db::list_held_sales(&pool().await, &other.manager_in, None, None, 50)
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

#[tokio::test]
async fn v17_an_accepted_sale_made_before_the_opening_count_takes_no_stock() {
    let shop = offline_shop(340).await;
    let old = two_sodas(&shop, 80 * HOUR_MS, 1).await;
    hold(&shop, &old).await;
    succeeded(
        db::start_stock_tracking(&pool().await, &shop.owner, key(), "req", shop.soda, 50).await,
    );
    succeeded(accept(&shop.manager_in, old.sale_id).await);
    assert_eq!(on_hand(shop.org, shop.soda).await, 50);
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
