//! Closing a till whose device is lost or broken (slice 2c; POS-10; R-10;
//! Mwapsam, 2 Jan 2027), against real PostgreSQL with the real roles. Once
//! its device is revoked an Owner or Manager counts the drawer and closes the
//! session from another till with their PIN, or on their own phone with a
//! step-up. What is still open there blocks the close as always, and they
//! void each first.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL`. Uses
//! `scanpay_retail_disconnected_tills_test`. Each test seeds its own
//! organization.

use scanpay_retail::{
    db::{self, DisconnectedReader, SaleLineRequest},
    domain::{
        sale::{TenderIntent, TenderKind},
        transit::{FareAmount, Leg, RouteName, RouteStops, Seats, TicketRequest},
    },
};
use scanpay_tx::{Cashier, CommandError, Terminal, testing};
use scanpay_types::{Currency, OrganizationId, Product};
use serde_json::Value;
use uuid::Uuid;

mod common;
use common::*;

/// Ends every device of `till`, as `revoke_device` does.
async fn disconnect(till: Uuid) {
    sqlx::query(
        "UPDATE shared.devices SET status = 'revoked', revoked_at = clock_timestamp(), \
         revoked_by_user_id = enrolled_by_user_id, version = version + 1 \
         WHERE till_ref = $1 AND status = 'active'",
    )
    .bind(till)
    .execute(&mut superuser().await)
    .await
    .unwrap();
}

/// Another till of `org`, still connected, with cashier `n` signed in.
async fn other_till(org: OrganizationId, n: u32) -> Cashier {
    let till = testing::seed_till(&options().await, org).await;
    at_till(&pool().await, &member(org, n, "cashier").await, org, till).await
}

async fn open_sale(shop: &Shop) -> Uuid {
    let sale = Uuid::now_v7();
    let lines = [SaleLineRequest {
        product_id: shop.soda,
        quantity: 1,
    }];
    succeeded(db::create_sale(&pool().await, &shop.cashier, "req", sale, &lines).await);
    sale
}

/// An unpaid ticket sale of one seat, on a trip of `route`.
async fn open_ticket_sale(shop: &Shop, route: Uuid) -> Uuid {
    let pool = pool().await;
    let trip = succeeded(
        db::schedule_transit_trip(
            &pool,
            &shop.owner,
            key(),
            "req",
            route,
            "2099-01-01T08:00:00Z",
            Seats::parse(2).unwrap(),
            false,
        )
        .await,
    );
    let (sale, trip) = (Uuid::now_v7(), uuid(&trip, "trip_id"));
    let ticket = TicketRequest::new(Leg::parse(1, 2).unwrap(), None);
    succeeded(db::create_ticket_sale(&pool, &shop.cashier, "req", sale, trip, vec![ticket]).await);
    sale
}

async fn session_row(session: Uuid) -> (String, Option<Uuid>) {
    sqlx::query_as("SELECT state, closed_by_user_id FROM retail.till_sessions WHERE id = $1")
        .bind(session)
        .fetch_one(&mut superuser().await)
        .await
        .unwrap()
}

#[tokio::test]
async fn slice_2c_a_managers_pin_at_another_till_closes_a_disconnected_one() {
    let (pool, shop) = (pool().await, shop(100).await);
    let other = other_till(shop.org, 109).await;
    sell(&shop, &[(shop.soda, 1)], 1_500).await;
    let manager = Terminal::at_till(&other, shop.manager.user_id);
    let close = async |key, counted| {
        db::close_disconnected_till(&pool, &manager, key, "req", shop.till_session, k(counted))
            .await
    };
    assert_eq!(
        refused(close(key(), 11_500).await),
        "till_still_connected",
        "its own cashier still can"
    );
    disconnect(shop.cashier.till_id()).await;
    let again = key();
    let closed = succeeded(close(again, 11_500).await);
    assert_eq!(closed["state"], "closed", "{closed}");
    assert_eq!(closed["expected_cash_minor"], 11_500);
    assert_eq!(closed["variance_minor"], 0);
    assert_eq!(succeeded(close(again, 11_500).await), closed, "replayed");
    assert!(matches!(
        close(again, 11_400).await,
        Err(CommandError::IdempotencyConflict)
    ));
    assert_eq!(refused(close(key(), 11_500).await), "session_closed");
    assert_eq!(
        session_row(shop.till_session).await,
        ("closed".to_owned(), Some(shop.manager.user_id))
    );
    let counted: (Uuid, Option<Uuid>) = sqlx::query_as(
        "SELECT counted_by_user_id, cashier_session_ref FROM retail.till_session_counts \
         WHERE till_session_id = $1",
    )
    .bind(shop.till_session)
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(
        counted,
        (shop.manager.user_id, None),
        "the manager's count, never the other till's cashier's"
    );
    let audited: (Uuid, Option<Uuid>, Option<Uuid>) = sqlx::query_as(
        "SELECT actor_ref, session_ref, device_ref FROM shared.audit_records \
         WHERE action = 'close_disconnected_till' AND organization_id = $1",
    )
    .bind(shop.org.as_uuid())
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(
        audited,
        (
            shop.manager.user_id,
            Some(other.cashier_session_id()),
            Some(other.device_id())
        )
    );
}

#[tokio::test]
async fn slice_2c_on_ones_own_phone_the_close_takes_a_step_up() {
    let (pool, shop) = (pool().await, shop(110).await);
    disconnect(shop.cashier.till_id()).await;
    let close = async |key| {
        db::close_disconnected_till(
            &pool,
            &shop.manager_in,
            key,
            "req",
            shop.till_session,
            k(10_000),
        )
        .await
    };
    assert_eq!(refused(close(key()).await), "step_up_required");
    let for_another = confirmed(&shop.manager_in, "void_disconnected_sale").await;
    assert_eq!(refused(close(for_another).await), "step_up_required");
    assert_eq!(session_row(shop.till_session).await.0, "open");
    let confirmed = confirmed(&shop.manager_in, "close_disconnected_till").await;
    let closed = succeeded(close(confirmed).await);
    assert_eq!(closed["state"], "closed");
    assert_eq!(succeeded(close(confirmed).await), closed, "replayed");
}

#[tokio::test]
async fn slice_2c_only_an_owner_or_manager_of_that_business_closes_it() {
    let (pool, shop) = (pool().await, shop(120).await);
    let other = other_till(shop.org, 129).await;
    disconnect(shop.cashier.till_id()).await;
    let cashier = Terminal::at_till(&other, other.user_id());
    let session = shop.till_session;
    let refusal = db::close_disconnected_till(&pool, &cashier, key(), "req", session, k(1)).await;
    assert_eq!(refused(refusal), "not_permitted");

    let stranger = common::shop(125).await;
    let theirs = Terminal::at_till(&stranger.cashier, stranger.manager.user_id);
    for session in [session, Uuid::now_v7()] {
        let refusal =
            db::close_disconnected_till(&pool, &theirs, key(), "req", session, k(1)).await;
        assert_eq!(refused(refusal), "till_session_not_found");
    }
    // At a till, without a PIN, nothing about another till is found.
    let refusal = db::close_till_session(&pool, &other, key(), "req", session, k(10_000)).await;
    assert_eq!(refused(refusal), "till_session_not_found");
}

#[tokio::test]
async fn slice_2c_of_two_closing_at_once_one_succeeds() {
    let (pool, shop) = (pool().await, shop(130).await);
    disconnect(shop.cashier.till_id()).await;
    let (mine, owners) = (
        confirmed(&shop.manager_in, "close_disconnected_till").await,
        confirmed(&shop.owner, "close_disconnected_till").await,
    );
    let session = shop.till_session;
    let (one, two) = tokio::join!(
        db::close_disconnected_till(&pool, &shop.manager_in, mine, "a", session, k(10_000)),
        db::close_disconnected_till(&pool, &shop.owner, owners, "b", session, k(10_000)),
    );
    let (closed, other): (Vec<_>, Vec<_>) = [one, two].into_iter().partition(|r| {
        matches!(
            &r.as_ref().unwrap().outcome,
            scanpay_tx::Outcome::Succeeded(_)
        )
    });
    assert_eq!((closed.len(), other.len()), (1, 1));
    for refusal in other {
        assert_eq!(refused(refusal), "session_closed");
    }
}

#[tokio::test]
async fn slice_2c_a_difference_waits_for_approval_and_says_the_till_is_disconnected() {
    let (pool, shop) = (pool().await, shop(140).await);
    // An ordinary count first, which carries no such word.
    let counted = db::close_till_session(
        &pool,
        &shop.cashier,
        key(),
        "req",
        shop.till_session,
        k(9_000),
    )
    .await;
    assert_eq!(succeeded(counted)["state"], "counting");
    disconnect(shop.cashier.till_id()).await;
    let confirmed = confirmed(&shop.manager_in, "close_disconnected_till").await;
    let held = succeeded(
        db::close_disconnected_till(
            &pool,
            &shop.manager_in,
            confirmed,
            "req",
            shop.till_session,
            k(9_500),
        )
        .await,
    );
    assert_eq!(held["state"], "counting");
    assert_eq!(held["variance_minor"], -500);
    let events: Vec<(Value,)> = sqlx::query_as(
        "SELECT payload FROM shared.outbox_events \
         WHERE event_type = 'till_session.variance_held' AND aggregate_id = $1 \
         ORDER BY aggregate_version",
    )
    .bind(shop.till_session)
    .fetch_all(&mut superuser().await)
    .await
    .unwrap();
    assert!(events[0].0.get("till_disconnected").is_none());
    assert_eq!(events[1].0["till_disconnected"], true);
    assert_eq!(
        uuid(&events[1].0, "counted_by_user_id"),
        shop.manager.user_id
    );
}

#[tokio::test]
async fn slice_2c_an_open_sale_blocks_the_close_until_a_manager_voids_it() {
    let (pool, shop) = (pool().await, shop(150).await);
    let other = other_till(shop.org, 159).await;
    let (sale, second) = (open_sale(&shop).await, open_sale(&shop).await);
    let manager = Terminal::at_till(&other, shop.manager.user_id);
    let void = async |by: &Terminal, sale| {
        db::void_disconnected_sale(&pool, by, key(), "req", sale, "till lost").await
    };
    assert_eq!(refused(void(&manager, sale).await), "till_still_connected");
    disconnect(shop.cashier.till_id()).await;
    let close = async || {
        db::close_disconnected_till(&pool, &manager, key(), "req", shop.till_session, k(10_000))
            .await
    };
    assert_eq!(refused(close().await), "open_sales_remain");

    let listed = db::disconnected_till_sessions(&pool, DisconnectedReader::Terminal(&other))
        .await
        .unwrap();
    let listed = serde_json::to_value(listed).unwrap();
    assert_eq!(listed.as_array().unwrap().len(), 1, "{listed}");
    assert_eq!(uuid(&listed[0], "till_session_id"), shop.till_session);
    let open = listed[0]["open_items"].as_array().unwrap();
    assert_eq!(open.len(), 2);
    assert_eq!(open[0]["kind"], "sale");
    assert_eq!(uuid(&open[0], "id"), sale);
    assert_eq!(open[0]["total_minor"], 1_500);

    let cashier = Terminal::at_till(&other, other.user_id());
    assert_eq!(refused(void(&cashier, sale).await), "not_permitted");
    let stranger = common::shop(155).await;
    let theirs = Terminal::at_till(&stranger.cashier, stranger.manager.user_id);
    assert_eq!(refused(void(&theirs, sale).await), "sale_not_found");
    let unexplained = db::void_disconnected_sale(&pool, &manager, key(), "req", sale, " ").await;
    assert_eq!(refused(unexplained), "reason_required");

    assert_eq!(succeeded(void(&manager, sale).await)["state"], "voided");
    let on_phone = async |key| {
        db::void_disconnected_sale(&pool, &shop.manager_in, key, "req", second, "till lost").await
    };
    assert_eq!(refused(on_phone(key()).await), "step_up_required");
    let confirmed = confirmed(&shop.manager_in, "void_disconnected_sale").await;
    succeeded(on_phone(confirmed).await);
    assert_eq!(succeeded(close().await)["state"], "closed");
}

#[tokio::test]
async fn slice_2c_voiding_a_part_paid_sale_takes_its_cash_back_out() {
    let (pool, shop) = (pool().await, shop(160).await);
    let sale = open_sale(&shop).await;
    succeeded(
        db::record_tender(
            &pool,
            &shop.cashier,
            key(),
            "req",
            sale,
            TenderIntent {
                payable: k(1_500),
                amount: Some(k(500)),
                kind: TenderKind::Cash {
                    received: k(500),
                    change: k(0),
                },
            },
            true,
        )
        .await,
    );
    disconnect(shop.cashier.till_id()).await;
    let void = confirmed(&shop.owner, "void_disconnected_sale").await;
    succeeded(db::void_disconnected_sale(&pool, &shop.owner, void, "req", sale, "lost").await);
    let close = confirmed(&shop.owner, "close_disconnected_till").await;
    let closed = succeeded(
        db::close_disconnected_till(
            &pool,
            &shop.owner,
            close,
            "req",
            shop.till_session,
            k(10_000),
        )
        .await,
    );
    assert_eq!(closed["state"], "closed", "the float alone: {closed}");
}

#[tokio::test]
async fn slice_2c_a_disconnected_restaurant_tills_bills_and_orders_are_cleared() {
    let (pool, shop) = (pool().await, shop(170).await);
    testing::seed_product(&options().await, shop.org, Product::Restaurant).await;
    let other = other_till(shop.org, 179).await;
    let order = Uuid::now_v7();
    succeeded(db::open_order(&pool, &shop.cashier, "req", order, None).await);
    succeeded(db::add_order_line(&pool, &shop.cashier, key(), "req", order, shop.soda, 2).await);
    let bill = uuid(
        &succeeded(db::produce_bill(&pool, &shop.cashier, key(), "req", order).await),
        "bill_id",
    );
    let manager = Terminal::at_till(&other, shop.manager.user_id);
    let void = async |by: &Terminal| {
        db::void_disconnected_bill(&pool, by, key(), "req", bill, "till lost").await
    };
    let cancel = async |by: &Terminal| {
        db::cancel_disconnected_order(&pool, by, key(), "req", order, "till lost").await
    };
    assert_eq!(refused(void(&manager).await), "till_still_connected");
    assert_eq!(refused(cancel(&manager).await), "till_still_connected");
    disconnect(shop.cashier.till_id()).await;
    let cashier = Terminal::at_till(&other, other.user_id());
    assert_eq!(refused(void(&cashier).await), "not_permitted");
    assert_eq!(refused(cancel(&cashier).await), "not_permitted");
    let close = async || {
        let session = shop.till_session;
        db::close_disconnected_till(&pool, &manager, key(), "req", session, k(10_000)).await
    };
    assert_eq!(refused(close().await), "open_bills_remain");
    assert_eq!(succeeded(void(&manager).await)["status"], "voided");
    assert_eq!(refused(close().await), "open_orders_remain");
    assert_eq!(succeeded(cancel(&manager).await)["status"], "cancelled");
    assert_eq!(succeeded(close().await)["state"], "closed");
}

#[tokio::test]
async fn slice_2c_a_disconnected_transit_tills_ticket_sales_are_voided() {
    let (pool, shop) = (pool().await, shop(180).await);
    testing::seed_product(&options().await, shop.org, Product::Transit).await;
    let owner = &shop.owner;
    let route = succeeded(
        db::create_transit_route(
            &pool,
            owner,
            key(),
            "req",
            &RouteName::parse("Lusaka - Kabwe").unwrap(),
            &RouteStops::parse(&["Lusaka", "Kabwe"]).unwrap(),
        )
        .await,
    );
    let route = uuid(&route, "route_id");
    succeeded(
        db::set_transit_fare(
            &pool,
            owner,
            key(),
            "req",
            route,
            Leg::parse(1, 2).unwrap(),
            FareAmount::parse(15_000).unwrap(),
            Currency::Zmw,
            None,
        )
        .await,
    );
    let sale = open_ticket_sale(&shop, route).await;
    disconnect(shop.cashier.till_id()).await;
    let close = async |key| {
        db::close_disconnected_till(&pool, owner, key, "req", shop.till_session, k(10_000)).await
    };
    let first = confirmed(owner, "close_disconnected_till").await;
    assert_eq!(refused(close(first).await), "open_ticket_sales_remain");
    let void = async |key| {
        db::void_disconnected_ticket_sale(&pool, owner, key, "req", sale, "till lost").await
    };
    assert_eq!(refused(void(key()).await), "step_up_required");
    let confirmed_void = confirmed(owner, "void_disconnected_ticket_sale").await;
    assert_eq!(succeeded(void(confirmed_void).await)["status"], "voided");
    let second = confirmed(owner, "close_disconnected_till").await;
    assert_eq!(succeeded(close(second).await)["state"], "closed");
}

#[tokio::test]
async fn slice_2c_a_till_lists_its_own_branchs_lost_tills_and_a_manager_every_one() {
    let (pool, shop) = (pool().await, shop(190).await);
    let (_, _, there) = second_branch(&shop, 198).await;
    let other = other_till(shop.org, 199).await;
    disconnect(shop.cashier.till_id()).await;
    disconnect(there.cashier.till_id()).await;
    let here = db::disconnected_till_sessions(&pool, DisconnectedReader::Terminal(&other))
        .await
        .unwrap();
    let here: Vec<_> = here.iter().map(|s| s.till_session_id).collect();
    assert_eq!(here, [shop.till_session]);
    let every = db::disconnected_till_sessions(&pool, DisconnectedReader::Member(&shop.owner))
        .await
        .unwrap();
    assert_eq!(every.len(), 2);
    let cashier = signed_in(&pool, &shop.cashier_user, shop.org).await;
    assert!(matches!(
        db::disconnected_till_sessions(&pool, DisconnectedReader::Member(&cashier)).await,
        Err(CommandError::Refused("not_permitted"))
    ));
}
