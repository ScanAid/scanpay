//! Deciding a held offline sale at the till with a manager's PIN, or on the
//! manager's own phone with a step-up (slice 2f; POS-22; ADR-018), against
//! real PostgreSQL with the real roles. Shared checks the PIN and builds the
//! `Terminal`, built here directly as shared would.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL`. Uses
//! `scanpay_retail_held_sales_at_till_test`. Each test seeds its own
//! organization.

use scanpay_retail::{
    db::{self, OfflineSale, SaleReader},
    domain::{report::ReportPeriod, sale::ClientFigures},
};
use scanpay_tx::{Cashier, CommandError, SignedIn, Terminal, authenticate_cashier, testing};
use serde_json::{Value, json};
use uuid::Uuid;

mod common;
use common::*;

/// Two sodas at 14 kwacha (the catalogue says 15), so the sale is held.
async fn held(shop: &Shop, who: &Cashier, counter: u32) -> OfflineSale {
    let mut sale = two_sodas(shop, HOUR_MS, counter).await;
    sale.lines[0].unit_price_minor = 1_400;
    sale.figures = ClientFigures {
        payable: k(2_800),
        cash_received: k(5_000),
        change: k(2_200),
    };
    let held = succeeded(db::sync_sale(&pool().await, who, "req", &sale).await);
    assert_eq!(held["status"], "held_for_review", "{held}");
    sale
}

async fn status(sale: Uuid) -> String {
    sqlx::query_scalar("SELECT status FROM retail.held_sales WHERE sale_id = $1")
        .bind(sale)
        .fetch_one(&mut superuser().await)
        .await
        .unwrap()
}

/// A Manager of `shop` other than the one it comes with, on their own phone.
async fn second_manager(shop: &Shop, n: u32) -> SignedIn {
    let second = member(shop.org, n, "manager").await;
    signed_in(&pool().await, &second, shop.org).await
}

#[tokio::test]
async fn slice_2f_a_managers_pin_at_the_till_decides_a_held_sale() {
    let (pool, shop) = (pool().await, offline_shop(100).await);
    let (kept, dropped) = (
        held(&shop, &shop.cashier, 1).await,
        held(&shop, &shop.cashier, 2).await,
    );
    let manager = Terminal::at_till(&shop.cashier, shop.manager.user_id);
    let accepted =
        db::accept_held_sale(&pool, &manager, key(), "req", kept.sale_id, None, None).await;
    let accepted = succeeded(accepted);
    assert_eq!(accepted["state"], "completed", "{accepted}");
    assert_eq!(
        uuid(&accepted, "created_by_user_id"),
        shop.cashier.user_id(),
        "still the cashier's sale"
    );
    let rejected =
        db::reject_held_sale(&pool, &manager, key(), "req", dropped.sale_id, "twice").await;
    assert_eq!(succeeded(rejected)["status"], "rejected");

    for action in ["accept_held_sale", "reject_held_sale"] {
        let audited: (Uuid, Option<Uuid>, Option<Uuid>) = sqlx::query_as(
            "SELECT actor_ref, session_ref, device_ref FROM shared.audit_records \
             WHERE action = $1 AND organization_id = $2",
        )
        .bind(action)
        .bind(shop.org.as_uuid())
        .fetch_one(&mut superuser().await)
        .await
        .unwrap();
        assert_eq!(
            audited,
            (
                shop.manager.user_id,
                Some(shop.cashier.cashier_session_id()),
                Some(shop.cashier.device_id())
            ),
            "{action}: the manager, at that till"
        );
    }
}

#[tokio::test]
async fn slice_2f_a_cashiers_pin_decides_nothing() {
    let (pool, shop) = (pool().await, offline_shop(110).await);
    let sale = held(&shop, &shop.cashier, 1).await.sale_id;
    let other = member(shop.org, 119, "cashier").await;
    let resolve = || db::Resolve {
        resolution: db::Resolution::NewSale,
        reason: "no",
        stock: None,
        made_by: None,
    };
    for who in [shop.cashier.user_id(), other.user_id] {
        let who = Terminal::at_till(&shop.cashier, who);
        for answer in [
            db::accept_held_sale(&pool, &who, key(), "req", sale, None, None).await,
            db::reject_held_sale(&pool, &who, key(), "req", sale, "no").await,
            db::resolve_held_sale(&pool, &who, key(), "req", sale, resolve()).await,
        ] {
            assert_eq!(refused(answer), "not_permitted");
        }
    }
    assert_eq!(status(sale).await, "held");
}

#[tokio::test]
async fn slice_2f_who_made_or_uploaded_a_sale_never_decides_it_with_their_pin() {
    let (pool, shop) = (pool().await, offline_shop(120).await);
    let till = shop.cashier.till_id();
    let manager = at_till(&pool, &shop.manager, shop.org, till).await;
    let sale = held(&shop, &manager, 1).await.sale_id;
    let own = Terminal::at_till(&shop.cashier, shop.manager.user_id);
    let ann = Some(shop.cashier.user_id());
    let accepted = db::accept_held_sale(&pool, &own, key(), "req", sale, None, ann).await;
    assert_eq!(refused(accepted), "self_review");
    let rejected = db::reject_held_sale(&pool, &own, key(), "req", sale, "mine").await;
    assert_eq!(refused(rejected), "self_review");
}

#[tokio::test]
async fn slice_2f_a_managers_own_sale_needs_an_owner() {
    let (pool, shop) = (pool().await, offline_shop(130).await);
    let till = shop.cashier.till_id();
    // The manager opened the till, and sold.
    succeeded(
        db::close_till_session(
            &pool,
            &shop.cashier,
            key(),
            "req",
            shop.till_session,
            k(10_000),
        )
        .await,
    );
    let manager = at_till(&pool, &shop.manager, shop.org, till).await;
    succeeded(db::open_till_session(&pool, &manager, key(), "req", till, k(0)).await);
    backdate_open_sessions(shop.org).await;
    // An hour-old sale could be from either session: the app says which.
    let session = sqlx::query_scalar(
        "SELECT id FROM retail.till_sessions WHERE till_id = $1 AND state = 'open'",
    )
    .bind(till)
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    let hold = async |counter: u32| {
        let mut sale = two_sodas(&shop, HOUR_MS, counter).await;
        sale.lines[0].unit_price_minor = 1_400;
        sale.figures = ClientFigures {
            payable: k(2_800),
            cash_received: k(2_800),
            change: k(0),
        };
        sale.till_session_id = Some(session);
        succeeded(db::sync_sale(&pool, &manager, "req", &sale).await);
        sale.sale_id
    };
    let (kept, dropped) = (hold(1).await, hold(2).await);
    let second = second_manager(&shop, 139).await;
    let second_at_till = Terminal::at_till(&manager, second.user_id());
    let answers = [
        db::accept_held_sale(&pool, &second_at_till, key(), "req", kept, None, None).await,
        db::reject_held_sale(&pool, &second_at_till, key(), "req", dropped, "no").await,
        db::accept_held_sale(&pool, &second, key(), "req", kept, None, None).await,
    ];
    for answer in answers {
        assert_eq!(refused(answer), "owner_required");
    }
    let owner = Terminal::at_till(&manager, shop.owner.user_id());
    succeeded(db::accept_held_sale(&pool, &owner, key(), "req", kept, None, None).await);
    succeeded(db::reject_held_sale(&pool, &owner, key(), "req", dropped, "no").await);
}

/// Naming a cashier doesn't take a Manager's sale past the Owner (review of
/// PR 35): a second Manager neither accepts nor resolves one a Manager made,
/// or may have made, whoever they say did.
#[tokio::test]
async fn slice_2f_naming_a_cashier_does_not_get_around_the_owner() {
    let (pool, shop) = (pool().await, offline_shop(200).await);
    let till = shop.cashier.till_id();
    let close = async |who: &Cashier, session, counted| {
        succeeded(db::close_till_session(&pool, who, key(), "req", session, k(counted)).await);
    };
    let open = async |who: &Cashier| {
        let opened = db::open_till_session(&pool, who, key(), "req", till, k(0)).await;
        uuid(&succeeded(opened), "till_session_id")
    };
    close(&shop.cashier, shop.till_session, 10_000).await;
    let manager = at_till(&pool, &shop.manager, shop.org, till).await;
    let theirs = open(&manager).await;
    // The manager's, as the app says; a copy of one Ann has open; and one
    // from an app that names no session.
    let (mut made, mut copy, unclear) = (
        two_sodas(&shop, 0, 1).await,
        two_sodas(&shop, 0, 2).await,
        two_sodas(&shop, 0, 3).await,
    );
    made.till_session_id = Some(theirs);
    copy.till_session_id = Some(theirs);
    close(&manager, theirs, 0).await;
    let anns = open(&shop.cashier).await;
    let lines = [db::SaleLineRequest {
        product_id: shop.soda,
        quantity: 2,
    }];
    succeeded(db::create_sale(&pool, &shop.cashier, "req", copy.sale_id, &lines).await);
    for sale in [&made, &copy, &unclear] {
        let held = succeeded(db::sync_sale(&pool, &shop.cashier, "req", sale).await);
        assert_eq!(held["status"], "held_for_review", "{held}");
    }

    let second = second_manager(&shop, 209).await;
    let second = Terminal::at_till(&shop.cashier, second.user_id());
    let owner = Terminal::at_till(&shop.cashier, shop.owner.user_id());
    let ann = Some(shop.cashier.user_id());
    let accept = async |who: &Terminal, sale: Uuid| {
        db::accept_held_sale(&pool, who, key(), "req", sale, None, ann).await
    };
    let resolve = async |who: &Terminal, resolution| {
        let resolve = db::Resolve {
            resolution,
            reason: "Ann's",
            stock: None,
            made_by: ann,
        };
        db::resolve_held_sale(&pool, who, key(), "req", copy.sale_id, resolve).await
    };
    for answer in [
        accept(&second, made.sale_id).await,
        accept(&second, unclear.sale_id).await,
        resolve(&second, db::Resolution::NewSale).await,
        resolve(&second, db::Resolution::Reconcile).await,
    ] {
        assert_eq!(refused(answer), "owner_required");
    }
    let expected: i64 = sqlx::query_scalar(
        "SELECT coalesce(sum(amount_minor), 0)::bigint FROM retail.cash_movements \
         WHERE till_session_id = $1",
    )
    .bind(anns)
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(expected, 0, "nothing went into Ann's drawer");
    // The Owner says who made them.
    succeeded(accept(&owner, made.sale_id).await);
    succeeded(accept(&owner, unclear.sale_id).await);
    succeeded(resolve(&owner, db::Resolution::Reconcile).await);
}

#[tokio::test]
async fn slice_2f_on_ones_own_phone_a_decision_takes_a_step_up_once() {
    let (pool, shop) = (pool().await, offline_shop(140).await);
    let (first, second) = (
        held(&shop, &shop.cashier, 1).await.sale_id,
        held(&shop, &shop.cashier, 2).await.sale_id,
    );
    let who = &shop.manager_in;
    let accept =
        async |key, sale| db::accept_held_sale(&pool, who, key, "req", sale, None, None).await;
    assert_eq!(refused(accept(key(), first).await), "step_up_required");
    let rejected = db::reject_held_sale(&pool, who, key(), "req", first, "no").await;
    assert_eq!(refused(rejected), "step_up_required");
    let for_rejecting = confirmed(who, "reject_held_sale").await;
    assert_eq!(
        refused(accept(for_rejecting, first).await),
        "step_up_required",
        "one for another command"
    );
    assert_eq!(status(first).await, "held");

    let confirmed = confirmed(who, "accept_held_sale").await;
    let done = succeeded(accept(confirmed, first).await);
    assert_eq!(succeeded(accept(confirmed, first).await), done, "replayed");
    assert!(matches!(
        accept(confirmed, second).await,
        Err(CommandError::IdempotencyConflict)
    ));
}

#[tokio::test]
async fn slice_2f_a_lost_reply_is_replayed_after_signing_in_again() {
    let (pool, shop) = (pool().await, offline_shop(150).await);
    let sale = held(&shop, &shop.cashier, 1).await.sale_id;
    let again = key();
    let accept = async |cashier: &Cashier, by: Uuid| {
        let at_till = Terminal::at_till(cashier, by);
        db::accept_held_sale(&pool, &at_till, again, "req", sale, None, None).await
    };
    let first = succeeded(accept(&shop.cashier, shop.manager.user_id).await);
    let seeded = testing::seed_cashier_session(
        &options().await,
        &shop.cashier_user,
        shop.org,
        shop.cashier.device_id(),
    )
    .await;
    assert_eq!(
        refused(accept(&shop.cashier, shop.manager.user_id).await),
        "session_not_active",
        "the ended session can't"
    );
    let signed_in_again = authenticate_cashier(&pool, &seeded.token).await;
    let cashier = signed_in_again.unwrap().unwrap();
    let replayed = accept(&cashier, shop.manager.user_id).await.unwrap();
    assert!(replayed.replayed);
    assert_eq!(succeeded(Ok(replayed)), first);
    let sales = count("pos_sales", shop.org).await;
    assert_eq!(sales, 1, "never a second one");
}

#[tokio::test]
async fn slice_2f_a_till_lists_only_its_own_held_sales() {
    let (pool, shop) = (pool().await, offline_shop(160).await);
    let sale = held(&shop, &shop.cashier, 1).await.sale_id;
    let list = async |who: &Cashier| {
        let who = SaleReader::Terminal(who);
        let page = db::list_held_sales(&pool, who, Some("held"), None, 50, None).await;
        let held = page.unwrap().held;
        held.iter()
            .map(|h| h["sale_id"].clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(list(&shop.cashier).await, [json!(sale)]);
    let elsewhere = testing::seed_till(&options().await, shop.org).await;
    let other = member(shop.org, 169, "cashier").await;
    let other = at_till(&pool, &other, shop.org, elsewhere).await;
    assert!(list(&other).await.is_empty(), "another till's");
    let stranger = offline_shop(170).await;
    assert!(list(&stranger.cashier).await.is_empty(), "another shop's");
}

/// Slice 2f: a rejected sale's cash is expected in no drawer, so it is named
/// at cash-up, and to the owner, even when the count matches.
#[tokio::test]
async fn slice_2f_a_rejected_sale_is_named_at_cash_up_and_in_the_owners_report() {
    let (pool, shop) = (pool().await, offline_shop(180).await);
    let sale = held(&shop, &shop.cashier, 1).await;
    let close = async |counted: i64| {
        let session = shop.till_session;
        succeeded(
            db::close_till_session(&pool, &shop.cashier, key(), "req", session, k(counted)).await,
        )
    };
    let refused_close =
        db::close_till_session(&pool, &shop.cashier, key(), "req", shop.till_session, k(1)).await;
    assert_eq!(refused(refused_close), "held_sales_remain");
    let manager = Terminal::at_till(&shop.cashier, shop.manager.user_id);
    succeeded(db::reject_held_sale(&pool, &manager, key(), "req", sale.sale_id, "twice").await);

    // A count that doesn't match names it, and not what it came to, which
    // would say what to count.
    let counting = close(12_800).await;
    assert_eq!(counting["state"], "counting", "{counting}");
    let named = &counting["rejected_sales"][0];
    assert_eq!(named["sale_id"], json!(sale.sale_id));
    assert_eq!(named["reject_reason"], "twice");
    assert_eq!(named["payable_minor"], Value::Null);
    let closed = close(10_000).await;
    assert_eq!(closed["state"], "closed", "the drawer matches");
    let named = &closed["rejected_sales"];
    assert_eq!(named.as_array().unwrap().len(), 1, "{closed}");
    assert_eq!(named[0]["payable_minor"], 2_800);

    let report = async |who: &SignedIn, period: ReportPeriod, branch| {
        db::rejected_sales_report(&pool, who, period, branch, None, 50).await
    };
    let rows = report(&shop.owner, recent().await, None)
        .await
        .unwrap()
        .rows;
    assert_eq!(rows.len(), 1, "{rows:?}");
    let row = &rows[0];
    assert_eq!(row["sale_id"], json!(sale.sale_id));
    assert_eq!(row["maker_user_id"], json!(shop.cashier.user_id()));
    assert_eq!(row["rejected_by_user_id"], json!(shop.manager.user_id));
    assert_eq!(row["payable_minor"], 2_800);
    let branch: Uuid = row["branch_id"].as_str().unwrap().parse().unwrap();
    let here = report(&shop.owner, recent().await, Some(branch)).await;
    assert_eq!(here.unwrap().rows.len(), 1);
    let past = ReportPeriod::parse("2020-01-01", "2020-01-31").unwrap();
    assert!(
        report(&shop.owner, past, None)
            .await
            .unwrap()
            .rows
            .is_empty()
    );

    let other = offline_shop(190).await;
    let theirs = report(&other.owner, recent().await, None).await.unwrap();
    assert!(theirs.rows.is_empty(), "another organization's");
    let cashier = signed_in(&pool, &shop.cashier_user, shop.org).await;
    assert!(matches!(
        report(&cashier, recent().await, None).await,
        Err(CommandError::Refused("not_permitted"))
    ));
}

#[tokio::test]
async fn slice_2f_managers_are_told_once_a_session() {
    let (pool, shop) = (pool().await, offline_shop(195).await);
    let first = async |who: &Cashier, session: Uuid| {
        db::first_held_sales_refusal(&pool, who, "req", session)
            .await
            .unwrap()
    };
    assert!(first(&shop.cashier, shop.till_session).await);
    assert!(!first(&shop.cashier, shop.till_session).await);
    let till = shop.cashier.till_id();
    let manager = at_till(&pool, &shop.manager, shop.org, till).await;
    assert!(!first(&manager, shop.till_session).await, "whoever closes");
    assert!(
        first(&shop.cashier, Uuid::now_v7()).await,
        "another session"
    );
}
