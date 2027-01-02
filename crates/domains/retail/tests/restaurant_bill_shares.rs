//! V32, M2 (decided by Mwapsam 31 Dec 2026): one Restaurant bill, several
//! payments. Any cashier at the bill's till makes a share of what is owed, by
//! dishes, equally, or all of it; the till session's opener records its
//! payment; each has its own receipt number. The bill stays open until the
//! last one, which pays it, closes the order and takes stock out. Against
//! real PostgreSQL with the real roles.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL`. Uses
//! `scanpay_retail_restaurant_bill_shares_test`.

use scanpay_retail::{
    db::{self, SaleReader},
    domain::{
        restaurant_bill::BillSplit,
        restaurant_bill_share::{ShareItem, ShareRequest},
        sale::{RecordedMethod, TenderIntent, TenderKind},
        tax::TaxRate,
    },
};
use scanpay_tx::{Cashier, CommandError, Completed, SignedIn, testing};
use scanpay_types::Product;
use serde_json::Value;
use uuid::Uuid;

mod common;
use common::{
    at_till, k, key, member, on_hand, options, pool, product, refused, shop_address, signed_in,
    succeeded, superuser, user, uuid,
};

struct Cafe {
    org: scanpay_types::OrganizationId,
    owner: SignedIn,
    owner_at_till: Cashier,
    /// Opened the till session, so takes payments.
    host: Cashier,
    /// Another cashier at the till.
    waiter: Cashier,
    soda: Uuid,
    bream: Uuid,
}

async fn cafe(n: u32) -> Cafe {
    let pool = pool().await;
    let owner_user = user(n).await;
    let org = testing::seed_organization(&options().await, owner_user.user_id, "active").await;
    testing::seed_product(&options().await, org, Product::Restaurant).await;
    let till = testing::seed_till(&options().await, org).await;
    let owner_at_till = at_till(&pool, &owner_user, org, till).await;
    let host = at_till(&pool, &member(org, n + 1, "cashier").await, org, till).await;
    let waiter = at_till(&pool, &member(org, n + 2, "cashier").await, org, till).await;
    succeeded(db::open_till_session(&pool, &host, key(), "req", till, k(10_000)).await);
    Cafe {
        org,
        owner: signed_in(&pool, &owner_user, org).await,
        owner_at_till,
        host,
        waiter,
        soda: product(org, "Soda", 1_500).await,
        bream: product(org, "Bream", 5_000).await,
    }
}

/// A bill of `lines` (product, quantity), by the waiter: its order and id.
async fn billed(cafe: &Cafe, lines: &[(Uuid, u32)]) -> (Uuid, Uuid) {
    let pool = pool().await;
    let order = Uuid::now_v7();
    succeeded(db::open_order(&pool, &cafe.waiter, "req", order, None).await);
    for (dish, quantity) in lines {
        succeeded(
            db::add_order_line(&pool, &cafe.waiter, key(), "req", order, *dish, *quantity).await,
        );
    }
    let bill = succeeded(db::produce_bill(&pool, &cafe.waiter, key(), "req", order).await);
    (order, uuid(&bill, "bill_id"))
}

async fn make(who: &Cashier, bill: Uuid, what: ShareRequest) -> Result<Completed, CommandError> {
    db::make_bill_share(&pool().await, who, key(), "req", bill, what, true).await
}

async fn made(who: &Cashier, bill: Uuid, what: ShareRequest) -> (Uuid, i64) {
    let made = succeeded(make(who, bill, what).await);
    let share = &made["share"];
    assert_eq!(share["state"], "held", "{made}");
    (
        uuid(share, "share_id"),
        share["amount_minor"].as_i64().unwrap(),
    )
}

fn dish(line_no: i16, unit_no: i32, shared_by: i16) -> ShareItem {
    ShareItem {
        line_no,
        unit_no,
        shared_by,
    }
}

fn items(items: &[ShareItem]) -> ShareRequest {
    ShareRequest::Items(items.to_vec())
}

fn recorded(amount: i64, method: RecordedMethod) -> TenderIntent {
    TenderIntent {
        payable: k(amount),
        amount: None,
        kind: TenderKind::Recorded {
            method,
            reference: None,
        },
    }
}

fn card(amount: i64) -> TenderIntent {
    recorded(amount, RecordedMethod::Card)
}

fn cash(payable: i64, received: i64, change: i64) -> TenderIntent {
    TenderIntent {
        payable: k(payable),
        amount: None,
        kind: TenderKind::Cash {
            received: k(received),
            change: k(change),
        },
    }
}

async fn pay(
    who: &Cashier,
    bill: Uuid,
    share: Uuid,
    intent: TenderIntent,
) -> Result<Completed, CommandError> {
    db::pay_bill_share(&pool().await, who, key(), "req", bill, share, intent, true).await
}

async fn release(who: &Cashier, bill: Uuid, share: Uuid) -> Result<Completed, CommandError> {
    db::release_bill_share(&pool().await, who, key(), "req", bill, share).await
}

async fn read(cafe: &Cafe, bill: Uuid) -> Value {
    db::get_bill(&pool().await, &cafe.waiter, bill)
        .await
        .unwrap()
        .unwrap()
}

async fn order_status(cafe: &Cafe, order: Uuid) -> Value {
    db::get_order(&pool().await, &cafe.waiter, order)
        .await
        .unwrap()
        .unwrap()["status"]
        .clone()
}

/// Moves a hold into the past. The transition trigger allows no such change,
/// so it is switched off for this connection.
async fn expire(share: Uuid) {
    let mut conn = superuser().await;
    sqlx::query("SET session_replication_role = replica")
        .execute(&mut conn)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE retail.restaurant_bill_shares \
         SET created_at = created_at - interval '11 minutes', \
             held_until = held_until - interval '11 minutes' WHERE id = $1",
    )
    .bind(share)
    .execute(&mut conn)
    .await
    .unwrap();
}

#[tokio::test]
async fn v32_three_people_pay_equal_shares_and_the_last_one_pays_the_bill() {
    let cafe = cafe(10).await;
    let pool = pool().await;
    succeeded(db::start_stock_tracking(&pool, &cafe.owner, key(), "req", cafe.bream, 10).await);
    let (order, bill) = billed(&cafe, &[(cafe.bream, 2)]).await;

    let (first, a) = made(&cafe.waiter, bill, ShareRequest::Equal(3)).await;
    let (second, b) = made(&cafe.waiter, bill, ShareRequest::Join(first)).await;
    let (third, c) = made(&cafe.waiter, bill, ShareRequest::Join(first)).await;
    assert_eq!([a, b, c], [3_333, 3_333, 3_334], "K 100.00 by three");

    let one = succeeded(pay(&cafe.host, bill, first, card(3_333)).await);
    assert_eq!(one["share"]["state"], "paid");
    assert_eq!(one["bill"]["status"], "open");
    assert_eq!(one["bill"]["paid_minor"], 3_333);
    assert_eq!(one["bill"]["remaining_minor"], 6_667);
    assert!(one["bill"]["receipt_number"].is_null());
    assert_eq!(order_status(&cafe, order).await, "billed");
    assert_eq!(on_hand(cafe.org, cafe.bream).await, 10, "stock waits");

    let mobile = recorded(3_334, RecordedMethod::MobileMoney);
    let two = succeeded(pay(&cafe.host, bill, third, mobile).await);
    let last = succeeded(pay(&cafe.host, bill, second, card(3_333)).await);
    assert_eq!(last["bill"]["status"], "paid");
    assert_eq!(last["bill"]["remaining_minor"], 0);
    assert_eq!(order_status(&cafe, order).await, "closed");
    assert_eq!(on_hand(cafe.org, cafe.bream).await, 8);

    let numbers = [&one, &two, &last].map(|paid| paid["share"]["receipt_number"].clone());
    assert!(
        numbers[0].is_string() && numbers[0] != numbers[1] && numbers[1] != numbers[2],
        "each payment has its own number: {numbers:?}"
    );
    assert_eq!(
        last["bill"]["receipt_number"], numbers[2],
        "the bill carries the last payment's number"
    );
    let tender = &last["bill"]["tenders"][0];
    assert_eq!(uuid(tender, "share_id"), first);

    let events: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM shared.outbox_events \
         WHERE event_type = 'restaurant_bill.completed' AND aggregate_id = $1",
    )
    .bind(bill)
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(events, 1, "one bill completes once");
}

#[tokio::test]
async fn v32_dishes_are_paid_whole_or_shared_to_the_ngwee() {
    let cafe = cafe(20).await;
    let (_, bill) = billed(&cafe, &[(cafe.bream, 2), (cafe.soda, 1)]).await;
    // One bream shared by three, the other and the soda by one of them.
    let (a, first) = made(&cafe.waiter, bill, items(&[dish(1, 1, 3)])).await;
    let (_, second) = made(&cafe.waiter, bill, items(&[dish(1, 1, 3)])).await;
    let what = [dish(1, 1, 3), dish(1, 2, 1), dish(2, 1, 1)];
    let (_, third) = made(&cafe.waiter, bill, items(&what)).await;
    assert_eq!(
        [first, second, third],
        [1_666, 1_666, 1_668 + 5_000 + 1_500]
    );
    assert_eq!(
        refused(make(&cafe.waiter, bill, items(&[dish(1, 1, 3)])).await),
        "nothing_to_share"
    );
    // One leaves: what they held is owed again, and another takes the rest.
    let gone = succeeded(release(&cafe.waiter, bill, a).await);
    assert_eq!(gone["share"]["state"], "released");
    assert_eq!(gone["bill"]["shares"].as_array().unwrap().len(), 2);
    assert_eq!(
        refused(make(&cafe.waiter, bill, items(&[dish(1, 2, 1)])).await),
        "item_taken"
    );
    let (_, rest) = made(&cafe.waiter, bill, items(&[dish(1, 1, 1)])).await;
    assert_eq!(rest, 1_666, "what is left of the dish");
    let shown = read(&cafe, bill).await;
    let sum: i64 = shown["shares"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["amount_minor"].as_i64().unwrap())
        .sum();
    assert_eq!(sum, 11_500);
    let listed = shown["shares"][1]["items"].as_array().unwrap();
    assert_eq!(listed.len(), 3);
    assert_eq!(listed[0]["amount_minor"], 1_668);
}

#[tokio::test]
async fn v32_the_taxes_of_the_shares_add_up_to_the_bills() {
    let cafe = cafe(30).await;
    let pool = pool().await;
    let rate = TaxRate::parse_percent("16").unwrap();
    succeeded(db::create_tax_rate(&pool, &cafe.owner, key(), "req", rate, None).await);
    let (_, bill) = billed(&cafe, &[(cafe.bream, 2)]).await;
    let (first, _) = made(&cafe.waiter, bill, ShareRequest::Equal(3)).await;
    let (second, _) = made(&cafe.waiter, bill, ShareRequest::Join(first)).await;
    let (third, _) = made(&cafe.waiter, bill, ShareRequest::All).await;
    let mut taxes = Vec::new();
    for (share, amount) in [(first, 3_333), (second, 3_333), (third, 3_334)] {
        let paid = succeeded(pay(&cafe.host, bill, share, card(amount)).await);
        taxes.push(paid["share"]["tax_minor"].as_i64().unwrap());
    }
    // 16/116 of 33.33 is 4.597, of 66.66 is 9.194, of 100.00 is 13.793.
    assert_eq!(taxes, [460, 459, 460]);
    assert_eq!(read(&cafe, bill).await["tax"]["tax_minor"], 1_379);
}

#[tokio::test]
async fn v32_what_is_left_is_split_again_after_someone_has_paid() {
    let cafe = cafe(40).await;
    let (_, bill) = billed(&cafe, &[(cafe.bream, 2)]).await;
    let (own, _) = made(&cafe.waiter, bill, items(&[dish(1, 1, 1)])).await;
    succeeded(pay(&cafe.host, bill, own, card(5_000)).await);
    let (half, amount) = made(&cafe.waiter, bill, ShareRequest::Equal(2)).await;
    assert_eq!(amount, 2_500, "equally divides what is still owed");
    succeeded(pay(&cafe.host, bill, half, card(2_500)).await);
    assert_eq!(
        refused(make(&cafe.waiter, bill, items(&[dish(1, 2, 1)])).await),
        "split_by_items_closed",
        "nobody can say which dish an equal share paid for"
    );
    let (rest, amount) = made(&cafe.waiter, bill, ShareRequest::All).await;
    assert_eq!(amount, 2_500);
    let paid = succeeded(pay(&cafe.host, bill, rest, card(2_500)).await);
    assert_eq!(paid["bill"]["status"], "paid");
}

#[tokio::test]
async fn v32_a_split_is_joined_only_while_it_still_covers_what_is_owed() {
    let cafe = cafe(50).await;
    let (_, bill) = billed(&cafe, &[(cafe.bream, 2)]).await;
    let (own, _) = made(&cafe.waiter, bill, items(&[dish(1, 1, 1)])).await;
    let (half, _) = made(&cafe.waiter, bill, ShareRequest::Equal(2)).await;
    assert_eq!(
        refused(make(&cafe.waiter, bill, ShareRequest::Join(own)).await),
        "share_not_found",
        "a share by dishes is no equal split"
    );
    succeeded(release(&cafe.waiter, bill, own).await);
    assert_eq!(
        refused(make(&cafe.waiter, bill, ShareRequest::Join(half)).await),
        "split_changed",
        "K 75 is owed now, and the split was of K 50"
    );
    let (_, other) = billed(&cafe, &[(cafe.bream, 1)]).await;
    assert_eq!(
        refused(make(&cafe.waiter, other, ShareRequest::Join(half)).await),
        "share_not_found",
        "another bill's share"
    );
}

#[tokio::test]
async fn v32_part_of_a_bill_is_paid_by_card_or_mobile_money_only() {
    let cafe = cafe(60).await;
    let (_, bill) = billed(&cafe, &[(cafe.bream, 2)]).await;
    let (half, _) = made(&cafe.waiter, bill, ShareRequest::Equal(2)).await;
    for intent in [
        cash(5_000, 5_000, 0),
        recorded(5_000, RecordedMethod::BankTransfer),
        recorded(5_000, RecordedMethod::Other),
    ] {
        assert_eq!(
            refused(pay(&cafe.host, bill, half, intent).await),
            "split_tender_not_allowed"
        );
    }
    succeeded(pay(&cafe.host, bill, half, card(5_000)).await);
    let (rest, _) = made(&cafe.waiter, bill, ShareRequest::All).await;
    assert_eq!(
        refused(pay(&cafe.host, bill, rest, cash(5_000, 5_000, 0)).await),
        "split_tender_not_allowed",
        "the last part is a part too"
    );

    // One who pays the whole bill may pay cash, with change.
    let (_, whole) = billed(&cafe, &[(cafe.bream, 1)]).await;
    let (all, _) = made(&cafe.waiter, whole, ShareRequest::All).await;
    let paid = succeeded(pay(&cafe.host, whole, all, cash(5_000, 6_000, 1_000)).await);
    assert_eq!(paid["bill"]["status"], "paid");
    assert_eq!(paid["bill"]["tenders"][0]["change_minor"], 1_000);
    let kept: i64 = sqlx::query_scalar(
        "SELECT coalesce(sum(amount_minor), 0)::bigint FROM retail.cash_movements \
         WHERE organization_id = $1 AND kind = 'bill_in'",
    )
    .bind(cafe.org.as_uuid())
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(kept, 5_000, "only cash enters the till");
}

#[tokio::test]
async fn v32_a_share_is_paid_once_exactly_and_only_by_the_sessions_opener() {
    let cafe = cafe(70).await;
    let (_, bill) = billed(&cafe, &[(cafe.bream, 2)]).await;
    let (half, _) = made(&cafe.waiter, bill, ShareRequest::Equal(2)).await;
    assert_eq!(
        refused(pay(&cafe.waiter, bill, half, card(5_000)).await),
        "not_permitted"
    );
    assert_eq!(
        refused(pay(&cafe.host, bill, half, card(4_999)).await),
        "total_mismatch"
    );
    let part = TenderIntent {
        amount: Some(k(2_000)),
        ..card(5_000)
    };
    assert_eq!(
        refused(pay(&cafe.host, bill, half, part).await),
        "total_mismatch",
        "a payment is its share, whole"
    );
    assert_eq!(
        refused(pay(&cafe.host, bill, Uuid::now_v7(), card(5_000)).await),
        "share_not_found"
    );
    assert_eq!(
        refused(pay(&cafe.host, Uuid::now_v7(), half, card(5_000)).await),
        "bill_not_found"
    );
    succeeded(pay(&cafe.host, bill, half, card(5_000)).await);
    assert_eq!(
        refused(pay(&cafe.host, bill, half, card(5_000)).await),
        "share_not_held"
    );
    assert_eq!(
        refused(release(&cafe.waiter, bill, half).await),
        "share_not_held",
        "a paid share is final"
    );
    let (gone, _) = made(&cafe.waiter, bill, ShareRequest::All).await;
    succeeded(release(&cafe.waiter, bill, gone).await);
    assert_eq!(
        refused(pay(&cafe.host, bill, gone, card(5_000)).await),
        "share_not_held"
    );
}

#[tokio::test]
async fn v32_an_expired_hold_is_still_payable_until_another_share_needs_it() {
    let cafe = cafe(80).await;
    let (_, bill) = billed(&cafe, &[(cafe.bream, 2)]).await;
    let (late, _) = made(&cafe.waiter, bill, ShareRequest::Equal(2)).await;
    expire(late).await;
    succeeded(pay(&cafe.host, bill, late, card(5_000)).await);

    let (left, _) = made(&cafe.waiter, bill, ShareRequest::All).await;
    assert_eq!(
        refused(make(&cafe.waiter, bill, ShareRequest::All).await),
        "nothing_to_share",
        "a hold keeps what it is for"
    );
    expire(left).await;
    let (again, amount) = made(&cafe.waiter, bill, ShareRequest::All).await;
    assert_eq!(amount, 5_000);
    assert_eq!(
        refused(pay(&cafe.host, bill, left, card(5_000)).await),
        "share_not_held"
    );
    succeeded(pay(&cafe.host, bill, again, card(5_000)).await);
}

#[tokio::test]
async fn v32_a_bill_with_shares_is_not_voided_or_paid_around_them() {
    let cafe = cafe(90).await;
    let pool = pool().await;
    let void = async |bill| db::void_bill(&pool, &cafe.waiter, key(), "req", bill, "no").await;
    let tender = async |bill, intent| {
        db::tender_bill(&pool, &cafe.host, key(), "req", bill, intent, true).await
    };
    let (_, bill) = billed(&cafe, &[(cafe.bream, 2)]).await;
    let (half, _) = made(&cafe.waiter, bill, ShareRequest::Equal(2)).await;
    assert_eq!(refused(void(bill).await), "bill_has_shares");
    assert_eq!(
        refused(tender(bill, cash(10_000, 10_000, 0)).await),
        "bill_has_shares"
    );
    // A hold that ran out is in nobody's way.
    expire(half).await;
    assert_eq!(succeeded(void(bill).await)["status"], "voided");
    assert_eq!(
        refused(make(&cafe.waiter, bill, ShareRequest::All).await),
        "bill_not_open"
    );

    let (_, bill) = billed(&cafe, &[(cafe.bream, 2)]).await;
    let (half, _) = made(&cafe.waiter, bill, ShareRequest::Equal(2)).await;
    expire(half).await;
    let paid = succeeded(tender(bill, cash(10_000, 10_000, 0)).await);
    assert_eq!(paid["status"], "paid");

    let (_, bill) = billed(&cafe, &[(cafe.bream, 2)]).await;
    let (half, _) = made(&cafe.waiter, bill, ShareRequest::Equal(2)).await;
    succeeded(pay(&cafe.host, bill, half, card(5_000)).await);
    assert_eq!(refused(void(bill).await), "bill_has_tender");
    assert_eq!(refused(tender(bill, card(10_000)).await), "bill_has_shares");
}

#[tokio::test]
async fn v32_a_bill_paid_or_split_another_way_takes_no_shares() {
    let cafe = cafe(100).await;
    let pool = pool().await;
    let (_, bill) = billed(&cafe, &[(cafe.bream, 2)]).await;
    let part = TenderIntent {
        amount: Some(k(4_000)),
        ..card(10_000)
    };
    succeeded(db::tender_bill(&pool, &cafe.host, key(), "req", bill, part, true).await);
    assert_eq!(
        refused(make(&cafe.waiter, bill, ShareRequest::All).await),
        "bill_has_tender"
    );

    let order = Uuid::now_v7();
    succeeded(db::open_order(&pool, &cafe.waiter, "req", order, None).await);
    succeeded(db::add_order_line(&pool, &cafe.waiter, key(), "req", order, cafe.bream, 1).await);
    let split = succeeded(
        db::produce_split_bill(
            &pool,
            &cafe.waiter,
            key(),
            "req",
            order,
            BillSplit::Equal(2),
        )
        .await,
    );
    let part = uuid(&split["bills"][0], "bill_id");
    assert_eq!(
        refused(make(&cafe.waiter, part, ShareRequest::All).await),
        "bill_already_split"
    );
    // The old way is finished the old way, cash for a part included.
    let some = TenderIntent {
        amount: Some(k(1_000)),
        ..cash(2_500, 1_000, 0)
    };
    succeeded(db::tender_bill(&pool, &cafe.host, key(), "req", part, some, true).await);
}

#[tokio::test]
async fn v32_what_a_share_asks_for_is_checked() {
    let cafe = cafe(110).await;
    let (_, bill) = billed(&cafe, &[(cafe.bream, 2)]).await;
    let bad = [
        (ShareRequest::Equal(1), "share_people_invalid"),
        (ShareRequest::Equal(51), "share_people_invalid"),
        (items(&[]), "share_items_invalid"),
        (items(&[dish(1, 1, 0)]), "share_items_invalid"),
        (items(&[dish(1, 1, 51)]), "share_items_invalid"),
        (items(&[dish(0, 1, 1)]), "share_items_invalid"),
        (items(&[dish(1, 0, 1)]), "share_items_invalid"),
        (
            items(&[dish(1, 1, 2), dish(1, 1, 3)]),
            "share_items_invalid",
        ),
    ];
    for (what, code) in bad {
        let result = make(&cafe.waiter, bill, what.clone()).await;
        assert!(
            matches!(result, Err(CommandError::Refused(c)) if c == code),
            "{what:?}: {result:?}"
        );
    }
    for missing in [dish(1, 3, 1), dish(2, 1, 1)] {
        assert_eq!(
            refused(make(&cafe.waiter, bill, items(&[missing])).await),
            "item_not_found"
        );
    }
    // Half is held equally, so both dishes are more than is left.
    made(&cafe.waiter, bill, ShareRequest::Equal(2)).await;
    assert_eq!(
        refused(make(&cafe.waiter, bill, items(&[dish(1, 1, 1), dish(1, 2, 1)])).await),
        "amount_exceeds_remaining"
    );
    let sweet = product(cafe.org, "Sweet", 2).await;
    let (_, tiny) = billed(&cafe, &[(sweet, 1)]).await;
    for what in [ShareRequest::Equal(3), items(&[dish(1, 1, 3)])] {
        assert_eq!(
            refused(make(&cafe.waiter, tiny, what).await),
            "split_too_small"
        );
    }
}

#[tokio::test]
async fn v32_the_fiftieth_share_takes_all_that_is_left() {
    let cafe = cafe(120).await;
    let (_, bill) = billed(&cafe, &[(cafe.soda, 60)]).await;
    let mut shares = Vec::new();
    for unit in 1..=49 {
        shares.push(made(&cafe.waiter, bill, items(&[dish(1, unit, 1)])).await.0);
    }
    assert_eq!(
        refused(make(&cafe.waiter, bill, items(&[dish(1, 50, 1)])).await),
        "too_many_shares",
        "a fiftieth that left something could never be followed"
    );
    let (_, rest) = made(&cafe.waiter, bill, ShareRequest::All).await;
    assert_eq!(rest, 11 * 1_500);
}

#[tokio::test]
async fn v32_split_payments_need_recorded_tenders_on() {
    let cafe = cafe(130).await;
    let pool = pool().await;
    let (_, bill) = billed(&cafe, &[(cafe.bream, 2)]).await;
    let off = db::make_bill_share(
        &pool,
        &cafe.waiter,
        key(),
        "req",
        bill,
        ShareRequest::Equal(2),
        false,
    );
    assert_eq!(refused(off.await), "tender_kind_disabled");
    let (half, _) = made(&cafe.waiter, bill, ShareRequest::Equal(2)).await;
    let off = db::pay_bill_share(
        &pool,
        &cafe.host,
        key(),
        "req",
        bill,
        half,
        card(5_000),
        false,
    );
    assert_eq!(refused(off.await), "tender_kind_disabled");
    succeeded(release(&cafe.waiter, bill, half).await);
}

#[tokio::test]
async fn v32_a_retry_pays_once_and_a_reused_key_is_refused() {
    let cafe = cafe(140).await;
    let pool = pool().await;
    let (_, bill) = billed(&cafe, &[(cafe.bream, 2)]).await;
    let same = key();
    let ask = |what| db::make_bill_share(&pool, &cafe.waiter, same, "req", bill, what, true);
    let first = succeeded(ask(ShareRequest::Equal(2)).await);
    assert_eq!(succeeded(ask(ShareRequest::Equal(2)).await), first);
    assert!(matches!(
        ask(ShareRequest::Equal(3)).await,
        Err(CommandError::IdempotencyConflict)
    ));
    let share = uuid(&first["share"], "share_id");
    let same = key();
    let settle =
        |intent| db::pay_bill_share(&pool, &cafe.host, same, "req", bill, share, intent, true);
    let paid = succeeded(settle(card(5_000)).await);
    assert_eq!(succeeded(settle(card(5_000)).await), paid);
    assert!(matches!(
        settle(recorded(5_000, RecordedMethod::MobileMoney)).await,
        Err(CommandError::IdempotencyConflict)
    ));
    assert_eq!(paid["bill"]["tenders"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn r8_another_organizations_bill_takes_no_share() {
    let ours = cafe(150).await;
    let theirs = cafe(160).await;
    let (_, bill) = billed(&ours, &[(ours.bream, 2)]).await;
    let (half, _) = made(&ours.waiter, bill, ShareRequest::Equal(2)).await;
    assert_eq!(
        refused(make(&theirs.waiter, bill, ShareRequest::All).await),
        "bill_not_found"
    );
    assert_eq!(
        refused(pay(&theirs.host, bill, half, card(5_000)).await),
        "bill_not_found"
    );
    assert_eq!(
        refused(release(&theirs.waiter, bill, half).await),
        "bill_not_found"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn v32_two_at_once_never_take_the_same_money() {
    let cafe = cafe(170).await;
    let (_, bill) = billed(&cafe, &[(cafe.bream, 2)]).await;
    let (a, b) = tokio::join!(
        make(&cafe.waiter, bill, ShareRequest::All),
        make(&cafe.host, bill, ShareRequest::All)
    );
    let (won, lost) = match &a.as_ref().unwrap().outcome {
        scanpay_tx::Outcome::Succeeded(_) => (a, b),
        scanpay_tx::Outcome::Refused(_) => (b, a),
    };
    assert_eq!(refused(lost), "nothing_to_share");
    let share = uuid(&succeeded(won)["share"], "share_id");
    // A payment and a release at once: one wins, and neither deadlocks.
    let (paid, released) = tokio::join!(
        pay(&cafe.host, bill, share, card(10_000)),
        release(&cafe.waiter, bill, share)
    );
    let shown = read(&cafe, bill).await;
    if shown["status"] == "paid" {
        succeeded(paid);
        assert_eq!(refused(released), "bill_not_open");
    } else {
        succeeded(released);
        assert_eq!(refused(paid), "share_not_held");
        assert_eq!(shown["paid_minor"], 0);
    }
}

#[tokio::test]
async fn v32_each_payments_receipt_is_found_by_its_own_number() {
    let cafe = cafe(180).await;
    let pool = pool().await;
    shop_address(cafe.org, "Plot 1").await;
    let (_, bill) = billed(&cafe, &[(cafe.bream, 2)]).await;
    let (first, _) = made(&cafe.waiter, bill, ShareRequest::Equal(2)).await;
    let (second, _) = made(&cafe.waiter, bill, ShareRequest::All).await;
    let one = succeeded(pay(&cafe.host, bill, first, card(5_000)).await);
    let one = one["share"]["receipt_number"].as_str().unwrap().to_owned();
    let receipt = async |number: &str| {
        db::read_bill_receipt(&pool, SaleReader::Terminal(&cafe.host), number)
            .await
            .unwrap()
            .expect("a receipt")
    };
    let early = receipt(&one).await;
    assert_eq!(uuid(&early["share"], "share_id"), first);
    assert_eq!(early["status"], "open");
    assert_eq!(early["issued_at"], early["share"]["paid_at"]);
    let hidden = db::read_bill_receipt(&pool, SaleReader::Terminal(&cafe.waiter), &one).await;
    assert!(hidden.unwrap().is_none(), "not the session's opener");
    let reprint = async |number: &str| {
        db::reprint_bill_receipt(&pool, &cafe.owner_at_till, key(), "req", number).await
    };
    // POS-09: a reprint is of one receipt, numbered by itself, also while
    // others still have to pay.
    let again = succeeded(reprint(&one).await);
    assert_eq!(uuid(&again["share"], "share_id"), first);
    assert_eq!(again["reprint"]["reprint_no"], 1);

    shop_address(cafe.org, "Plot 2").await;
    let two = succeeded(pay(&cafe.host, bill, second, card(5_000)).await);
    let two = two["share"]["receipt_number"].as_str().unwrap().to_owned();
    assert_eq!(
        uuid(&receipt(&two).await["share"], "share_id"),
        second,
        "the bill's number is the last payment's"
    );
    // Slice 2d: each payment's receipt keeps the details it was issued with.
    assert_eq!(receipt(&one).await["branch_address"], "Plot 1");
    assert_eq!(receipt(&two).await["branch_address"], "Plot 2");
    let other = succeeded(reprint(&two).await);
    assert_eq!(other["reprint"]["reprint_no"], 1, "its own first reprint");
    assert_eq!(other["reprint_count"], 1);
    let again = succeeded(reprint(&one).await);
    assert_eq!(again["reprint"]["reprint_no"], 2);
    assert_eq!(receipt(&two).await["reprint_count"], 1);
    let printed: Vec<(Uuid, i32)> = sqlx::query_as(
        "SELECT share_id, reprint_no FROM retail.restaurant_bill_reprints \
         WHERE bill_id = $1 ORDER BY printed_at",
    )
    .bind(bill)
    .fetch_all(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(printed, [(first, 1), (second, 1), (first, 2)]);
    let audited: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM shared.audit_records \
         WHERE action = 'reprint_bill_receipt' AND target_id = $1",
    )
    .bind(first)
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(audited, 2, "the audit says whose receipt it was");
}

#[tokio::test]
async fn v32_a_bill_part_paid_is_finished_after_recorded_tenders_are_turned_off() {
    let cafe = cafe(190).await;
    let pool = pool().await;
    let tender = async |bill, intent, on| {
        db::tender_bill(&pool, &cafe.host, key(), "req", bill, intent, on).await
    };
    // Part paid by card, without a share.
    let (_, bill) = billed(&cafe, &[(cafe.bream, 2)]).await;
    let part = TenderIntent {
        amount: Some(k(4_000)),
        ..card(10_000)
    };
    assert_eq!(
        refused(tender(bill, part.clone(), false).await),
        "tender_kind_disabled",
        "no bill is started this way while it is off"
    );
    succeeded(tender(bill, part, true).await);
    assert_eq!(
        refused(tender(bill, cash(10_000, 6_000, 0), false).await),
        "split_tender_not_allowed"
    );
    let rest = recorded(10_000, RecordedMethod::MobileMoney);
    let paid = succeeded(tender(bill, rest, false).await);
    assert_eq!(paid["status"], "paid");

    // Part paid by a share: the others can still make and pay theirs.
    let (_, bill) = billed(&cafe, &[(cafe.bream, 2)]).await;
    let (half, _) = made(&cafe.waiter, bill, ShareRequest::Equal(2)).await;
    succeeded(pay(&cafe.host, bill, half, card(5_000)).await);
    let all = ShareRequest::All;
    let rest = db::make_bill_share(&pool, &cafe.waiter, key(), "req", bill, all, false).await;
    let rest = uuid(&succeeded(rest)["share"], "share_id");
    let last = card(5_000);
    let paid = db::pay_bill_share(&pool, &cafe.host, key(), "req", bill, rest, last, false).await;
    assert_eq!(succeeded(paid)["bill"]["status"], "paid");
}

#[tokio::test]
async fn v32_no_more_join_an_equal_split_than_it_was_made_for() {
    let cafe = cafe(200).await;
    let (_, bill) = billed(&cafe, &[(cafe.bream, 3)]).await;
    let (dish_share, _) = made(&cafe.waiter, bill, items(&[dish(1, 1, 1)])).await;
    let (first, amount) = made(&cafe.waiter, bill, ShareRequest::Equal(2)).await;
    assert_eq!(amount, 5_000);
    succeeded(release(&cafe.waiter, bill, dish_share).await);
    // K 100 is owed, but this split has only K 50 left to give.
    assert_eq!(
        refused(make(&cafe.waiter, bill, ShareRequest::Join(first)).await),
        "split_changed"
    );
    // A new split of the same sum between as many is another split.
    let (again, amount) = made(&cafe.waiter, bill, ShareRequest::Equal(2)).await;
    assert_eq!(amount, 5_000);
    let (_, amount) = made(&cafe.waiter, bill, ShareRequest::Join(again)).await;
    assert_eq!(amount, 5_000, "its second person joins it");
    assert_eq!(
        refused(make(&cafe.waiter, bill, ShareRequest::Join(again)).await),
        "nothing_to_share"
    );
}

#[tokio::test]
async fn v32_an_equal_split_counts_its_people_not_only_its_money() {
    let cafe = cafe(220).await;
    let platter = product(cafe.org, "Platter", 3_000).await;
    let (_, bill) = billed(&cafe, &[(platter, 3)]).await;
    let (first, a) = made(&cafe.waiter, bill, ShareRequest::Equal(3)).await;
    let (dish_share, d) = made(&cafe.waiter, bill, items(&[dish(1, 1, 3)])).await;
    let (_, b) = made(&cafe.waiter, bill, ShareRequest::Join(first)).await;
    let (_, c) = made(&cafe.waiter, bill, ShareRequest::Join(first)).await;
    assert_eq!([a, d, b, c], [3_000, 1_000, 3_000, 2_000]);
    succeeded(release(&cafe.waiter, bill, dish_share).await);
    // K 10 is owed again, which is what the split has left, but all three sit.
    assert_eq!(
        refused(make(&cafe.waiter, bill, ShareRequest::Join(first)).await),
        "split_changed"
    );
    let (_, rest) = made(&cafe.waiter, bill, ShareRequest::All).await;
    assert_eq!(rest, 1_000);
}

#[tokio::test]
async fn v32_an_equal_split_starts_only_with_room_for_all_its_people() {
    let cafe = cafe(230).await;
    let (_, bill) = billed(&cafe, &[(cafe.soda, 60)]).await;
    made(&cafe.waiter, bill, items(&[dish(1, 1, 1)])).await;
    assert_eq!(
        refused(make(&cafe.waiter, bill, ShareRequest::Equal(50)).await),
        "too_many_shares",
        "one share is there already, and a bill takes 50"
    );
    let (_, amount) = made(&cafe.waiter, bill, ShareRequest::Equal(49)).await;
    assert_eq!(amount, 59 * 1_500 / 49);
}

#[tokio::test]
async fn v32_one_who_leaves_an_equal_split_is_replaced() {
    let cafe = cafe(210).await;
    let (_, bill) = billed(&cafe, &[(cafe.bream, 2)]).await;
    let (first, _) = made(&cafe.waiter, bill, ShareRequest::Equal(3)).await;
    let (second, _) = made(&cafe.waiter, bill, ShareRequest::Join(first)).await;
    succeeded(release(&cafe.waiter, bill, first).await);
    let mut amounts = vec![];
    for _ in 0..2 {
        // Through the one who left, or anyone else of the split.
        let join = if amounts.is_empty() { first } else { second };
        amounts.push(made(&cafe.waiter, bill, ShareRequest::Join(join)).await.1);
    }
    assert_eq!(amounts, [3_333, 3_334]);
}
