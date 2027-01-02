//! V32, M3 (decided by Mwapsam 31 Dec 2026): guests order from their own
//! phones with the code on their table. A phone's first order waits for staff;
//! later ones go straight to the kitchen. A guest may hold a share of their
//! table's bill, and never starts or records a payment. Against real
//! PostgreSQL with the real roles.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL`. Uses `scanpay_retail_restaurant_guests_test`.

use scanpay_retail::{
    db::{self, CodeFor},
    domain::{
        product::ProductChange,
        restaurant::TableName,
        restaurant_bill::BillSplit,
        restaurant_bill_share::{ShareItem, ShareRequest},
        restaurant_guest::{GuestLine, GuestSetting},
        sale::{RecordedMethod, TenderIntent, TenderKind},
    },
};
use scanpay_tx::{
    Cashier, CommandError, Completed, GuestCaller, GuestToken, SignedIn, Terminal,
    authenticate_guest, find_table_code, testing,
};
use scanpay_types::{OrganizationId, Product};
use serde_json::Value;
use uuid::Uuid;

mod common;
use common::{
    at_till, confirmed, k, key, member, options, pool, product, refused, signed_in, succeeded,
    superuser, user, uuid,
};

struct Cafe {
    org: OrganizationId,
    owner: SignedIn,
    branch: Uuid,
    till: Uuid,
    session: Uuid,
    /// Opened the till that takes guests' orders.
    host: Cashier,
    /// At another till of the branch, whose session isn't open.
    waiter: Cashier,
    soda: Uuid,
    bream: Uuid,
    table: Uuid,
    code: String,
}

async fn table(owner: &SignedIn, name: &str) -> Uuid {
    let name = TableName::parse(name).unwrap();
    let made = db::create_restaurant_table(&pool().await, owner, key(), "req", &name, None).await;
    uuid(&succeeded(made), "table_id")
}

async fn code(owner: &SignedIn, code_for: CodeFor) -> String {
    let made = db::replace_table_code(&pool().await, owner, key(), "req", code_for).await;
    succeeded(made)["code"].as_str().unwrap().to_owned()
}

async fn set(
    owner: &SignedIn,
    branch: Uuid,
    version: i32,
    setting: GuestSetting,
) -> Result<Completed, CommandError> {
    db::set_guest_settings(&pool().await, owner, key(), "req", branch, version, setting).await
}

/// A cafe whose guests can order, with users `n` to `n + 2`.
async fn cafe(n: u32) -> Cafe {
    let pool = pool().await;
    let options = options().await;
    let owner_user = user(n).await;
    let org = testing::seed_organization(&options, owner_user.user_id, "active").await;
    testing::seed_product(&options, org, Product::Restaurant).await;
    let till = testing::seed_till(&options, org).await;
    let other_till = testing::seed_till(&options, org).await;
    let host = at_till(&pool, &member(org, n + 1, "cashier").await, org, till).await;
    let waiter = at_till(&pool, &member(org, n + 2, "cashier").await, org, other_till).await;
    let opened =
        succeeded(db::open_till_session(&pool, &host, key(), "req", till, k(10_000)).await);
    let owner = signed_in(&pool, &owner_user, org).await;
    let branch: Uuid = sqlx::query_scalar("SELECT branch_ref FROM retail.tills WHERE id = $1")
        .bind(till)
        .fetch_one(&mut superuser().await)
        .await
        .unwrap();
    let table = table(&owner, "Table 1").await;
    let code = code(&owner, CodeFor::Table(table)).await;
    succeeded(set(&owner, branch, 0, GuestSetting::Order { till }).await);
    Cafe {
        org,
        owner,
        branch,
        till,
        session: uuid(&opened, "till_session_id"),
        host,
        waiter,
        soda: product(org, "Soda", 1_500).await,
        bream: product(org, "Bream", 5_000).await,
        table,
        code,
    }
}

/// A new phone's token.
fn phone() -> GuestToken {
    let text = format!("{}{}", Uuid::now_v7().simple(), Uuid::now_v7().simple());
    text[21..].parse().unwrap()
}

fn dish(product: Uuid, quantity: u32) -> GuestLine {
    GuestLine {
        product,
        quantity,
        modifiers: vec![],
        options: vec![],
        note: None,
    }
}

/// Who the API finds behind a token and a code: the phone once it has
/// ordered, else the code.
async fn caller(code: &str, token: &GuestToken) -> Option<GuestCaller> {
    let pool = pool().await;
    if let Some(guest) = authenticate_guest(&pool, token).await.unwrap() {
        return Some(GuestCaller::Seated(guest));
    }
    find_table_code(&pool, &code.parse().unwrap())
        .await
        .unwrap()
        .map(GuestCaller::AtTable)
}

async fn send_as(
    code: &str,
    token: &GuestToken,
    id: Uuid,
    lines: Vec<GuestLine>,
) -> Result<Completed, CommandError> {
    let pool = pool().await;
    let caller = caller(code, token).await.expect("the code works");
    let scanned = find_table_code(&pool, &code.parse().unwrap())
        .await
        .unwrap();
    db::send_guest_order(&pool, &caller, scanned, token, "req", id, lines).await
}

async fn send(
    cafe: &Cafe,
    token: &GuestToken,
    lines: Vec<GuestLine>,
) -> Result<Completed, CommandError> {
    send_as(&cafe.code, token, Uuid::now_v7(), lines).await
}

/// A phone's order that is stored, and its id.
async fn sent(cafe: &Cafe, token: &GuestToken, lines: Vec<GuestLine>) -> Uuid {
    uuid(&succeeded(send(cafe, token, lines).await), "guest_order_id")
}

async fn confirm(who: &Cashier, order: Uuid) -> Result<Completed, CommandError> {
    db::confirm_guest_order(&pool().await, who, key(), "req", order).await
}

async fn refuse(who: &Cashier, order: Uuid, block: bool) -> Result<Completed, CommandError> {
    db::refuse_guest_order(&pool().await, who, key(), "req", order, "Not seated", block).await
}

async fn sitting(token: &GuestToken) -> Value {
    let pool = pool().await;
    let guest = authenticate_guest(&pool, token).await.unwrap().unwrap();
    db::read_guest_sitting(&pool, guest).await.unwrap()
}

async fn refuse_all(who: &Cashier, sitting: Uuid, block: bool) -> Result<Completed, CommandError> {
    db::refuse_waiting_orders(
        &pool().await,
        who,
        key(),
        "req",
        sitting,
        "Not seated",
        block,
    )
    .await
}

async fn take_back(token: &GuestToken, order: Uuid) -> Result<Completed, CommandError> {
    let pool = pool().await;
    let guest = authenticate_guest(&pool, token).await.unwrap().unwrap();
    db::withdraw_guest_order(&pool, guest, key(), "req", order).await
}

/// The table's order, once staff confirmed someone there.
async fn order_of(cafe: &Cafe) -> Option<Uuid> {
    sqlx::query_scalar(
        "SELECT id FROM retail.restaurant_orders WHERE table_id = $1 \
         AND status IN ('open', 'billed')",
    )
    .bind(cafe.table)
    .fetch_optional(&mut superuser().await)
    .await
    .unwrap()
}

async fn count(cafe: &Cafe, sql: &'static str) -> i64 {
    sqlx::query_scalar(sql)
        .bind(cafe.org.as_uuid())
        .fetch_one(&mut superuser().await)
        .await
        .unwrap()
}

/// A phone staff confirmed, with one bream ordered, and the table's order.
async fn seated(cafe: &Cafe) -> (GuestToken, Uuid) {
    let token = phone();
    let first = sent(cafe, &token, vec![dish(cafe.bream, 1)]).await;
    succeeded(confirm(&cafe.waiter, first).await);
    (
        token,
        order_of(cafe).await.expect("the table has its order"),
    )
}

#[tokio::test]
async fn v32_a_first_order_waits_for_staff_and_the_next_goes_straight_to_the_kitchen() {
    let cafe = cafe(10).await;
    let pool = pool().await;
    let token = phone();
    let with_note = GuestLine {
        note: Some(" No salt ".into()),
        ..dish(cafe.bream, 2)
    };
    let first = succeeded(send(&cafe, &token, vec![with_note, dish(cafe.soda, 1)]).await);
    assert_eq!(first["state"], "waiting", "{first}");
    assert_eq!(first["total_minor"], 11_500);
    assert_eq!(first["lines"][0]["note"], "No salt");
    assert_eq!(order_of(&cafe).await, None, "nothing is on the table yet");
    let feed = db::kitchen_feed(&pool, &cafe.host, 0, 10).await.unwrap();
    assert_eq!(feed["tickets"].as_array().unwrap().len(), 0);
    let waiting = db::list_waiting_guest_orders(&pool, &cafe.waiter).await;
    assert_eq!(waiting.unwrap(), vec![first.clone()], "at any till here");

    let id = uuid(&first, "guest_order_id");
    let confirmed = succeeded(confirm(&cafe.waiter, id).await);
    assert_eq!(confirmed["state"], "accepted");
    assert_eq!(succeeded(confirm(&cafe.host, id).await), confirmed, "again");
    let order = order_of(&cafe).await.unwrap();
    let shown = db::get_order(&pool, &cafe.host, order)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(shown["total_minor"], 11_500);
    assert_eq!(shown["till_session_id"], cafe.session.to_string());
    let feed = db::kitchen_feed(&pool, &cafe.host, 0, 10).await.unwrap();
    let lines = feed["tickets"][0]["lines"].as_array().unwrap().clone();
    assert_eq!(lines.len(), 2, "{feed}");
    assert!(lines.iter().any(|l| l["note"] == "No salt"), "{feed}");

    let next = succeeded(send(&cafe, &token, vec![dish(cafe.soda, 3)]).await);
    assert_eq!(next["state"], "accepted", "no one confirms it again");
    let shown = db::get_order(&pool, &cafe.host, order)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(shown["total_minor"], 16_000);
    let feed = db::kitchen_feed(&pool, &cafe.host, 0, 10).await.unwrap();
    assert_eq!(feed["tickets"].as_array().unwrap().len(), 2);
    let mine = sitting(&token).await;
    assert_eq!(mine["confirmed"], true);
    assert_eq!(mine["orders"].as_array().unwrap().len(), 2);
    assert_eq!(mine["bills"], serde_json::json!([]));
}

#[tokio::test]
async fn v32_each_phone_waits_once_and_joins_the_tables_one_order() {
    let cafe = cafe(20).await;
    let (_, order) = seated(&cafe).await;
    let friend = phone();
    let theirs = succeeded(send(&cafe, &friend, vec![dish(cafe.soda, 1)]).await);
    assert_eq!(theirs["state"], "waiting", "a new phone, unseen by staff");
    assert_eq!(
        refused(send(&cafe, &friend, vec![dish(cafe.soda, 1)]).await),
        "order_waiting"
    );
    succeeded(confirm(&cafe.host, uuid(&theirs, "guest_order_id")).await);
    assert_eq!(order_of(&cafe).await, Some(order));
    let mine = sitting(&friend).await;
    assert_eq!(
        mine["orders"].as_array().unwrap().len(),
        1,
        "only this phone's: {mine}"
    );
}

#[tokio::test]
async fn v32_the_same_order_twice_is_one_and_an_id_is_never_reused() {
    let cafe = cafe(30).await;
    let (token, id) = (phone(), Uuid::now_v7());
    let one = async |token, lines| send_as(&cafe.code, token, id, lines).await;
    let first = succeeded(one(&token, vec![dish(cafe.soda, 1)]).await);
    assert_eq!(
        succeeded(one(&token, vec![dish(cafe.soda, 1)]).await),
        first,
        "now as a phone, no longer as a code"
    );
    for (token, lines) in [
        (&token, vec![dish(cafe.soda, 2)]),
        (&phone(), vec![dish(cafe.soda, 1)]),
    ] {
        assert!(matches!(
            one(token, lines).await,
            Err(CommandError::IdempotencyConflict)
        ));
    }
    let orders = "SELECT count(*) FROM retail.restaurant_guest_orders WHERE organization_id = $1";
    assert_eq!(count(&cafe, orders).await, 1);
    let old: Uuid = "0193b3a7-0000-7000-8000-000000000001".parse().unwrap();
    assert_eq!(
        refused(send_as(&cafe.code, &phone(), old, vec![dish(cafe.soda, 1)]).await),
        "order_id_invalid"
    );
}

#[tokio::test]
async fn v32_what_a_scan_cannot_order() {
    let cafe = cafe(40).await;
    let pool = pool().await;
    let soda = || vec![dish(cafe.soda, 1)];
    let menu = code(
        &cafe.owner,
        CodeFor::Menu {
            branch: cafe.branch,
        },
    )
    .await;
    let by_menu = send_as(&menu, &phone(), Uuid::now_v7(), soda()).await;
    assert_eq!(refused(by_menu), "table_code_required");
    let nothing = send(&cafe, &phone(), vec![dish(Uuid::now_v7(), 1)]).await;
    assert_eq!(refused(nothing), "product_not_found");
    succeeded(
        db::take_dish_off_today(
            &pool,
            &cafe.owner,
            key(),
            "req",
            cafe.bream,
            Some(cafe.branch),
        )
        .await,
    );
    let off = send(
        &cafe,
        &phone(),
        vec![dish(cafe.soda, 1), dish(cafe.bream, 1)],
    )
    .await;
    assert_eq!(refused(off), "dish_off_today");
    let sittings = "SELECT count(*) FROM retail.restaurant_sittings WHERE organization_id = $1";
    assert_eq!(
        count(&cafe, sittings).await,
        0,
        "a refused order seats no one"
    );

    // A table staff already serve keeps to staff.
    let order = Uuid::now_v7();
    succeeded(db::open_order(&pool, &cafe.host, "req", order, Some(cafe.table)).await);
    assert_eq!(
        refused(send(&cafe, &phone(), soda()).await),
        "table_served_by_staff"
    );
    succeeded(db::cancel_order(&pool, &cafe.host, key(), "req", order, "left").await);

    // Off, and the till not open.
    succeeded(set(&cafe.owner, cafe.branch, 1, GuestSetting::Menu).await);
    assert_eq!(
        refused(send(&cafe, &phone(), soda()).await),
        "ordering_closed"
    );
    let till = cafe.till;
    succeeded(set(&cafe.owner, cafe.branch, 2, GuestSetting::Order { till }).await);
    succeeded(
        db::close_till_session(&pool, &cafe.host, key(), "req", cafe.session, k(10_000)).await,
    );
    assert_eq!(
        refused(send(&cafe, &phone(), soda()).await),
        "ordering_closed"
    );
}

#[tokio::test]
async fn v32_a_replaced_code_stops_at_once_and_who_is_seated_stays() {
    let cafe = cafe(50).await;
    let (token, _) = seated(&cafe).await;
    let held = caller(&cafe.code, &phone()).await.unwrap();
    let new = code(&cafe.owner, CodeFor::Table(cafe.table)).await;
    assert_ne!(new, cafe.code);
    assert!(caller(&cafe.code, &phone()).await.is_none(), "gone");
    // Looked up just before it was replaced.
    let late = db::send_guest_order(
        &pool().await,
        &held,
        None,
        &phone(),
        "req",
        Uuid::now_v7(),
        vec![dish(cafe.soda, 1)],
    )
    .await;
    assert_eq!(refused(late), "code_not_found");
    let next = succeeded(send(&cafe, &token, vec![dish(cafe.soda, 1)]).await);
    assert_eq!(next["state"], "accepted");
    let codes = db::list_table_codes(&pool().await, &cafe.owner, cafe.branch).await;
    let codes = codes.unwrap();
    assert_eq!(codes.len(), 1);
    assert_eq!(codes[0]["code"], new);
}

#[tokio::test]
async fn v32_a_refused_first_order_ends_the_sitting_and_a_blocked_phone_orders_no_more() {
    let cafe = cafe(60).await;
    let token = phone();
    let first = sent(&cafe, &token, vec![dish(cafe.soda, 1)]).await;
    let answer = succeeded(refuse(&cafe.waiter, first, false).await);
    assert_eq!(answer["state"], "refused");
    assert_eq!(answer["refuse_reason"], "Not seated");
    let mine = sitting(&token).await;
    assert_eq!(mine["state"], "closed");
    assert_eq!(mine["orders"][0]["refuse_reason"], "Not seated");
    assert_eq!(
        refused(send(&cafe, &token, vec![dish(cafe.soda, 1)]).await),
        "sitting_closed"
    );
    for late in [
        refuse(&cafe.waiter, first, false).await,
        confirm(&cafe.waiter, first).await,
    ] {
        assert_eq!(refused(late), "guest_order_decided");
    }

    // The table is free again. A phone blocked there stays so.
    seated(&cafe).await;
    let prank = phone();
    let order = sent(&cafe, &prank, vec![dish(cafe.soda, 99)]).await;
    succeeded(refuse(&cafe.host, order, true).await);
    assert_eq!(
        refused(send(&cafe, &prank, vec![dish(cafe.soda, 1)]).await),
        "phone_blocked"
    );
    assert_eq!(sitting(&prank).await["state"], "open", "the others stay");
}

#[tokio::test]
async fn v32_confirmed_and_refused_at_once_only_one_answer_stands() {
    let cafe = cafe(70).await;
    for _ in 0..5 {
        let token = phone();
        let order = sent(&cafe, &token, vec![dish(cafe.soda, 1)]).await;
        let (yes, no) = tokio::join!(
            confirm(&cafe.host, order),
            refuse(&cafe.waiter, order, false)
        );
        let on_table = order_of(&cafe).await;
        match sitting(&token).await["orders"][0]["state"]
            .as_str()
            .unwrap()
        {
            "accepted" => {
                succeeded(yes);
                assert_eq!(refused(no), "guest_order_decided");
                let order = on_table.expect("its order is open");
                let (pool, why) = (pool().await, "next round");
                succeeded(db::cancel_order(&pool, &cafe.host, key(), "req", order, why).await);
            }
            "refused" => {
                succeeded(no);
                assert_eq!(refused(yes), "guest_order_decided");
                assert_eq!(on_table, None);
            }
            other => panic!("{other}"),
        }
    }
}

#[tokio::test]
async fn v32_a_guest_takes_back_an_order_nobody_answered() {
    let cafe = cafe(250).await;
    let theirs = self::cafe(255).await;
    let pool = pool().await;
    let soda = || vec![dish(cafe.soda, 1)];
    let (token, friend, stranger) = (phone(), phone(), phone());
    let first = sent(&cafe, &token, soda()).await;
    sent(&cafe, &friend, soda()).await;
    sent(&theirs, &stranger, vec![dish(theirs.soda, 1)]).await;
    for other in [&friend, &stranger] {
        assert_eq!(
            refused(take_back(other, first).await),
            "guest_order_not_found"
        );
    }
    let back = succeeded(take_back(&token, first).await);
    assert_eq!(back["state"], "withdrawn", "{back}");
    assert_eq!(back["refuse_reason"], Value::Null);
    assert_eq!(succeeded(take_back(&token, first).await), back, "again");
    for late in [
        confirm(&cafe.host, first).await,
        refuse(&cafe.host, first, true).await,
    ] {
        assert_eq!(refused(late), "guest_order_decided");
    }
    let waiting = db::list_waiting_guest_orders(&pool, &cafe.host).await;
    assert_eq!(waiting.unwrap().len(), 1, "the friend's still waits");

    // They may order again; what staff answered stays.
    let second = sent(&cafe, &token, soda()).await;
    succeeded(confirm(&cafe.host, second).await);
    assert_eq!(
        refused(take_back(&token, second).await),
        "guest_order_decided"
    );
    let prank = phone();
    let third = sent(&cafe, &prank, soda()).await;
    succeeded(refuse(&cafe.host, third, false).await);
    assert_eq!(
        refused(take_back(&prank, third).await),
        "guest_order_decided"
    );

    // Also once ordering is switched off.
    let fourth = sent(&cafe, &prank, soda()).await;
    succeeded(set(&cafe.owner, cafe.branch, 1, GuestSetting::Off).await);
    succeeded(take_back(&prank, fourth).await);
    let audited: Vec<(String, Option<Uuid>)> = sqlx::query_as(
        "SELECT actor_kind, actor_ref FROM shared.audit_records \
         WHERE action = 'withdraw_guest_order' AND target_id = $1 AND outcome = 'succeeded'",
    )
    .bind(fourth)
    .fetch_all(&mut superuser().await)
    .await
    .unwrap();
    let guest = authenticate_guest(&pool, &prank).await.unwrap().unwrap();
    assert_eq!(audited, [("guest".to_owned(), Some(guest.phone_id()))]);
}

#[tokio::test]
async fn v32_taken_back_and_confirmed_at_once_only_one_stands() {
    let cafe = cafe(260).await;
    for _ in 0..5 {
        let token = phone();
        let order = sent(&cafe, &token, vec![dish(cafe.soda, 1)]).await;
        let (back, yes) = tokio::join!(take_back(&token, order), confirm(&cafe.host, order));
        let (won, lost, lines) = match sitting(&token).await["orders"][0]["state"].as_str() {
            Some("withdrawn") => (back, yes, 0),
            Some("accepted") => (yes, back, 1),
            other => panic!("{other:?}"),
        };
        succeeded(won);
        assert_eq!(refused(lost), "guest_order_decided");
        let on_table: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM retail.restaurant_order_lines WHERE guest_order_id = $1",
        )
        .bind(order)
        .fetch_one(&mut superuser().await)
        .await
        .unwrap();
        assert_eq!(on_table, lines);
    }
}

/// A table whose only order was taken back holds nothing up, and never stays
/// tied to a till that has closed since.
#[tokio::test]
async fn v32_a_table_left_with_nothing_waiting_is_free() {
    let cafe = cafe(270).await;
    let pool = pool().await;
    let soda = || vec![dish(cafe.soda, 1)];
    let token = phone();
    let only = sent(&cafe, &token, soda()).await;
    succeeded(take_back(&token, only).await);
    let close = db::close_till_session(&pool, &cafe.host, key(), "req", cafe.session, k(10_000));
    assert_eq!(succeeded(close.await)["state"], "closed");
    assert_eq!(sitting(&token).await["state"], "closed");
    succeeded(db::open_till_session(&pool, &cafe.host, key(), "req", cafe.till, k(0)).await);
    let next = phone();
    let order = sent(&cafe, &next, soda()).await;
    succeeded(take_back(&next, order).await);

    // Staff serve the table meanwhile: phones are told so, old and new.
    let opened = Uuid::now_v7();
    let table = Some(cafe.table);
    succeeded(db::open_order(&pool, &cafe.host, "req", opened, table).await);
    for token in [&next, &phone()] {
        assert_eq!(
            refused(send(&cafe, token, soda()).await),
            "table_served_by_staff"
        );
    }
    let scanned = find_table_code(&pool, &cafe.code.parse().unwrap()).await;
    let menu = db::read_guest_menu(&pool, &scanned.unwrap().unwrap()).await;
    assert_eq!(menu.unwrap()["ordering"], "served_by_staff");
    succeeded(db::cancel_order(&pool, &cafe.host, key(), "req", opened, "left").await);

    let closed = db::close_restaurant_table(&pool, &cafe.owner, key(), "req", cafe.table, 1).await;
    succeeded(closed);
    assert_eq!(sitting(&next).await["state"], "closed");
}

/// Task 24: two waiters answer the same guest.
#[tokio::test]
async fn v32_confirmed_twice_at_once_is_one_order_and_one_ticket() {
    let cafe = cafe(240).await;
    let pool = pool().await;
    for round in 1..=5 {
        let order = sent(&cafe, &phone(), vec![dish(cafe.soda, 2)]).await;
        let (one, two) = tokio::join!(confirm(&cafe.host, order), confirm(&cafe.waiter, order));
        assert_eq!(succeeded(one), succeeded(two));
        let orders = "SELECT count(*) FROM retail.restaurant_orders WHERE organization_id = $1";
        assert_eq!(count(&cafe, orders).await, 1, "the table has one order");
        let feed = db::kitchen_feed(&pool, &cafe.host, 0, 10).await.unwrap();
        assert_eq!(feed["tickets"].as_array().unwrap().len(), round);
    }
    let open = order_of(&cafe).await.unwrap();
    let shown = db::get_order(&pool, &cafe.host, open).await;
    assert_eq!(shown.unwrap().unwrap()["total_minor"], 5 * 3_000);
}

#[tokio::test]
async fn v32_two_phones_at_once_share_one_sitting_and_one_phone_joins_once() {
    let cafe = cafe(80).await;
    let (a, b) = (phone(), phone());
    let soda = || vec![dish(cafe.soda, 1)];
    let (one, two) = tokio::join!(send(&cafe, &a, soda()), send(&cafe, &b, soda()));
    assert_eq!(
        succeeded(one)["sitting_id"],
        succeeded(two)["sitting_id"],
        "one table, one sitting"
    );

    // One phone, two first orders, both looked up before either joined.
    let other = table(&cafe.owner, "Table 2").await;
    let other = code(&cafe.owner, CodeFor::Table(other)).await;
    let token = phone();
    let scanned = caller(&other, &token).await.unwrap();
    let pool = pool().await;
    let order = async || {
        db::send_guest_order(&pool, &scanned, None, &token, "req", Uuid::now_v7(), soda()).await
    };
    let (one, two) = tokio::join!(order(), order());
    let (stored, second) = match one.as_ref().map(|c| &c.outcome) {
        Ok(scanpay_tx::Outcome::Succeeded(_)) => (one, two),
        _ => (two, one),
    };
    succeeded(stored);
    assert_eq!(refused(second), "order_waiting");
}

#[tokio::test]
async fn v32_a_price_changed_while_waiting_is_never_charged_unseen() {
    let cafe = cafe(90).await;
    let order = sent(&cafe, &phone(), vec![dish(cafe.soda, 1)]).await;
    let dearer = ProductChange::parse(1, None, Some(2_000), None, None, None).unwrap();
    succeeded(
        db::update_product(&pool().await, &cafe.owner, key(), "req", cafe.soda, &dearer).await,
    );
    assert_eq!(
        refused(confirm(&cafe.host, order).await),
        "guest_order_changed"
    );
    assert_eq!(order_of(&cafe).await, None, "nothing of it is kept");
    succeeded(refuse(&cafe.host, order, false).await);
}

#[tokio::test]
async fn v32_a_guest_holds_a_share_and_only_staff_record_its_payment() {
    let cafe = cafe(100).await;
    let pool = pool().await;
    let (token, order) = seated(&cafe).await;
    let friend = phone();
    let theirs = sent(&cafe, &friend, vec![dish(cafe.soda, 1)]).await;
    let hold = async |token: &GuestToken, what, recorded| {
        let guest = authenticate_guest(&pool, token).await.unwrap().unwrap();
        db::hold_guest_share(&pool, guest, key(), "req", what, recorded).await
    };
    let bream = ShareRequest::Items(vec![ShareItem {
        line_no: 1,
        unit_no: 1,
        shared_by: 1,
    }]);
    assert_eq!(
        refused(hold(&token, bream.clone(), true).await),
        "bill_not_found"
    );
    let bill = succeeded(db::produce_bill(&pool, &cafe.waiter, key(), "req", order).await);
    let bill = uuid(&bill, "bill_id");
    assert_eq!(
        refused(hold(&friend, bream.clone(), true).await),
        "phone_not_confirmed"
    );
    assert_eq!(refused(confirm(&cafe.host, theirs).await), "order_not_open");
    assert_eq!(
        refused(send(&cafe, &token, vec![dish(cafe.soda, 1)]).await),
        "order_has_bill"
    );
    let held = succeeded(hold(&token, bream.clone(), true).await);
    assert_eq!(held["state"], "held");
    assert_eq!(held["amount_minor"], 5_000);
    assert_eq!(
        refused(hold(&token, ShareRequest::Equal(2), true).await),
        "share_already_held"
    );
    let mine = sitting(&token).await;
    assert_eq!(mine["bills"][0]["remaining_minor"], 5_000);
    assert_eq!(mine["bills"][0]["shares"][0]["mine"], true);
    let theirs = sitting(&friend).await;
    assert_eq!(theirs["bills"], serde_json::json!([]), "not confirmed");
    let tenders = "SELECT count(*) FROM retail.restaurant_bill_tenders WHERE organization_id = $1";
    assert_eq!(count(&cafe, tenders).await, 0, "a hold pays nothing");

    let card = TenderIntent {
        payable: k(5_000),
        amount: None,
        kind: TenderKind::Recorded {
            method: RecordedMethod::Card,
            reference: None,
        },
    };
    let share = uuid(&held, "share_id");
    succeeded(db::pay_bill_share(&pool, &cafe.host, key(), "req", bill, share, card, true).await);
    let mine = sitting(&token).await;
    assert_eq!(
        mine["state"], "closed",
        "paid in full, so the table is free"
    );
    assert_eq!(mine["bills"][0]["remaining_minor"], 0);
    assert_eq!(
        sitting(&friend).await["orders"][0]["state"],
        "refused",
        "one still waiting goes with it"
    );
    assert_eq!(refused(hold(&token, bream, true).await), "sitting_closed");
}

#[tokio::test]
async fn v32_a_waiting_order_holds_the_till_and_the_table_until_it_is_answered() {
    let cafe = cafe(110).await;
    let pool = pool().await;
    let first = succeeded(send(&cafe, &phone(), vec![dish(cafe.soda, 1)]).await);
    let sitting_id = uuid(&first, "sitting_id");
    let close = || db::close_till_session(&pool, &cafe.host, key(), "req", cafe.session, k(10_000));
    assert_eq!(refused(close().await), "guest_orders_waiting");
    let table = db::close_restaurant_table(&pool, &cafe.owner, key(), "req", cafe.table, 1).await;
    assert_eq!(refused(table), "guest_orders_waiting");
    let end = |who| db::close_sitting(&pool, who, key(), "req", sitting_id, "No one is there");
    assert_eq!(succeeded(end(&cafe.waiter).await)["state"], "closed");
    assert_eq!(refused(end(&cafe.waiter).await), "sitting_closed");
    succeeded(close().await);
}

#[tokio::test]
async fn v32_a_bill_split_by_staff_shows_every_part() {
    let cafe = cafe(113).await;
    let pool = pool().await;
    let (token, order) = seated(&cafe).await;
    let split = BillSplit::Equal(2);
    let split = db::produce_split_bill(&pool, &cafe.waiter, key(), "req", order, split).await;
    let first = uuid(&succeeded(split)["bills"][0], "bill_id");
    let cash = TenderIntent {
        payable: k(2_500),
        amount: None,
        kind: TenderKind::Cash {
            received: k(2_500),
            change: k(0),
        },
    };
    succeeded(db::tender_bill(&pool, &cafe.host, key(), "req", first, cash, false).await);
    let mine = sitting(&token).await;
    assert_eq!(mine["state"], "open", "a part is still owed");
    let parts: Vec<_> = mine["bills"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| (b["status"].as_str().unwrap(), b["remaining_minor"].as_i64()))
        .collect();
    assert_eq!(parts, [("paid", Some(0)), ("open", Some(2_500))]);
    let guest = authenticate_guest(&pool, &token).await.unwrap().unwrap();
    let held = db::hold_guest_share(&pool, guest, key(), "req", ShareRequest::All, true).await;
    assert_eq!(refused(held), "bill_already_split");
}

/// Slice 2c: the till that takes guests' orders is lost with one waiting.
#[tokio::test]
async fn v32_a_manager_clears_a_lost_tills_waiting_order_from_anywhere() {
    for (n, by_pin) in [(180, false), (185, true)] {
        let cafe = cafe(n).await;
        let pool = pool().await;
        let order = sent(&cafe, &phone(), vec![dish(cafe.soda, 1)]).await;
        let at_waiters = Terminal::at_till(&cafe.waiter, cafe.owner.user_id());
        let with_pin = async || {
            let reason = "Till lost";
            db::refuse_disconnected_guest_order(
                &pool,
                &at_waiters,
                key(),
                "req",
                order,
                reason,
                false,
            )
            .await
        };
        assert_eq!(refused(with_pin().await), "till_still_connected");
        sqlx::query(
            "UPDATE shared.devices SET status = 'revoked', revoked_at = clock_timestamp(), \
             revoked_by_user_id = enrolled_by_user_id, version = version + 1 \
             WHERE till_ref = $1 AND status = 'active'",
        )
        .bind(cafe.till)
        .execute(&mut superuser().await)
        .await
        .unwrap();
        let close = async || {
            let key = confirmed(&cafe.owner, "close_disconnected_till").await;
            let (who, session) = (&cafe.owner, cafe.session);
            db::close_disconnected_till(&pool, who, key, "req", session, k(10_000)).await
        };
        assert_eq!(refused(close().await), "guest_orders_waiting");
        let cashier = signed_in(&pool, &member(cafe.org, n + 3, "cashier").await, cafe.org).await;
        let as_member = async |who: &SignedIn| {
            db::refuse_guest_order_as_member(&pool, who, key(), "req", order, "Till lost", false)
                .await
        };
        assert!(as_member(&cashier).await.is_err(), "a cashier may not");
        let answered = if by_pin {
            with_pin().await
        } else {
            as_member(&cafe.owner).await
        };
        assert_eq!(succeeded(answered)["state"], "refused");
        assert_eq!(succeeded(close().await)["state"], "closed");
    }
}

#[tokio::test]
async fn v32_a_confirmed_table_ends_with_its_order_not_by_hand() {
    let cafe = cafe(120).await;
    let pool = pool().await;
    let (token, order) = seated(&cafe).await;
    let id = uuid(&sitting(&token).await, "sitting_id");
    let by_hand = db::close_sitting(&pool, &cafe.host, key(), "req", id, "left").await;
    assert_eq!(refused(by_hand), "sitting_has_order");
    // Any till of the branch serves it, but only its own cancels it.
    succeeded(db::add_order_line(&pool, &cafe.waiter, key(), "req", order, cafe.soda, 1).await);
    let elsewhere = db::cancel_order(&pool, &cafe.waiter, key(), "req", order, "left").await;
    assert_eq!(refused(elsewhere), "order_not_found");
    // The waiter who confirmed the phone opened the order, so at its till
    // another cashier can't cancel it; the Owner can.
    let by_host = db::cancel_order(&pool, &cafe.host, key(), "req", order, "left").await;
    assert_eq!(refused(by_host), "cancel_not_allowed");
    let (owner, why) = (&cafe.owner, "left");
    succeeded(db::cancel_order_as_member(&pool, owner, key(), "req", order, why).await);
    assert_eq!(sitting(&token).await["state"], "closed");
}

/// Review of PR 35: whoever holds a photo of the code reads nobody's bill.
#[tokio::test]
async fn v32_only_a_confirmed_phone_reads_the_tables_bill() {
    let cafe = cafe(190).await;
    let pool = pool().await;
    let (guest, order) = seated(&cafe).await;
    let friend = phone();
    let theirs = sent(&cafe, &friend, vec![dish(cafe.soda, 1)]).await;
    succeeded(confirm(&cafe.host, theirs).await);
    let (ignored, refused, blocked) = (phone(), phone(), phone());
    for (token, answer) in [
        (&ignored, None),
        (&refused, Some(false)),
        (&blocked, Some(true)),
    ] {
        let id = sent(&cafe, token, vec![dish(cafe.soda, 1)]).await;
        if let Some(block) = answer {
            succeeded(refuse(&cafe.host, id, block).await);
        }
    }
    succeeded(db::produce_bill(&pool, &cafe.waiter, key(), "req", order).await);
    let holder = authenticate_guest(&pool, &guest).await.unwrap().unwrap();
    let all = ShareRequest::All;
    succeeded(db::hold_guest_share(&pool, holder, key(), "req", all, true).await);
    for (token, mine) in [(&guest, true), (&friend, false)] {
        let shown = sitting(token).await;
        assert_eq!(shown["bills"][0]["shares"][0]["mine"], mine, "{shown}");
    }
    let bills = async |token| sitting(token).await["bills"].as_array().unwrap().len();
    for token in [&ignored, &refused, &blocked] {
        assert_eq!(bills(token).await, 0);
        let orders = sitting(token).await["orders"].as_array().unwrap().len();
        assert_eq!(orders, 1, "it still sees its own");
    }
}

/// Review of PR 35: one table's phones never fill the branch's list, and
/// staff clear them all at once.
#[tokio::test]
async fn v32_ten_orders_wait_at_a_table_and_staff_refuse_them_together() {
    let cafe = cafe(200).await;
    let pool = pool().await;
    let (guest, order) = seated(&cafe).await;
    let id = uuid(&sitting(&guest).await, "sitting_id");
    let soda = || vec![dish(cafe.soda, 1)];
    let crowd: Vec<GuestToken> = (0..10).map(|_| phone()).collect();
    for token in &crowd {
        sent(&cafe, token, soda()).await;
    }
    let late = phone();
    assert_eq!(
        refused(send(&cafe, &late, soda()).await),
        "too_many_orders_waiting"
    );
    let unknown = authenticate_guest(&pool, &late).await.unwrap();
    assert!(unknown.is_none(), "it never joined");
    let next = succeeded(send(&cafe, &guest, soda()).await);
    assert_eq!(next["state"], "accepted", "a confirmed phone still orders");

    // Another table's order is still listed, and isn't touched.
    let table = table(&cafe.owner, "Table 2").await;
    let code = code(&cafe.owner, CodeFor::Table(table)).await;
    let there = succeeded(send_as(&code, &phone(), Uuid::now_v7(), soda()).await);
    let waiting = db::list_waiting_guest_orders(&pool, &cafe.waiter).await;
    let waiting = waiting.unwrap();
    assert_eq!(waiting.len(), 11);
    assert_eq!(waiting[10], there);

    let viewer = member(cafe.org, 203, "viewer").await;
    let viewer = at_till(&pool, &viewer, cafe.org, cafe.till).await;
    assert_eq!(
        refused(refuse_all(&viewer, id, true).await),
        "not_permitted"
    );
    let all = succeeded(refuse_all(&cafe.waiter, id, true).await);
    assert_eq!(all["refused_count"], 10, "{all}");
    assert_eq!(all["state"], "open", "the table keeps its order: {all}");
    let waiting = db::list_waiting_guest_orders(&pool, &cafe.waiter).await;
    assert_eq!(waiting.unwrap(), vec![there.clone()]);
    for token in &crowd {
        assert_eq!(refused(send(&cafe, token, soda()).await), "phone_blocked");
    }
    let mine = sitting(&crowd[0]).await;
    assert_eq!(mine["orders"][0]["refuse_reason"], "Not seated");
    assert_eq!(mine["blocked"], true);
    assert_eq!(sitting(&guest).await["blocked"], false);
    assert_eq!(order_of(&cafe).await, Some(order));
    let none = succeeded(refuse_all(&cafe.waiter, id, false).await);
    assert_eq!(none["refused_count"], 0, "nothing waits");
    sent(&cafe, &late, soda()).await;

    // A table nobody confirmed is free again, as when its last is refused.
    // Switched off first: that stops new orders, not staff's answer.
    let off = set(&cafe.owner, cafe.branch, 1, GuestSetting::Off).await;
    succeeded(off);
    let there = uuid(&there, "sitting_id");
    let all = succeeded(refuse_all(&cafe.host, there, false).await);
    assert_eq!(
        (&all["state"], &all["refused_count"]),
        (&"closed".into(), &1.into())
    );
    assert_eq!(
        refused(refuse_all(&cafe.host, there, false).await),
        "sitting_closed"
    );
}

/// Task 22: ten full tables fill the list of 100, and an eleventh's order is
/// still on it.
#[tokio::test]
async fn v32_every_table_that_waits_is_on_the_staffs_list() {
    let cafe = cafe(230).await;
    let soda = || vec![dish(cafe.soda, 1)];
    for n in 0..10 {
        let table = table(&cafe.owner, &format!("Full {n}")).await;
        let code = code(&cafe.owner, CodeFor::Table(table)).await;
        for _ in 0..10 {
            succeeded(send_as(&code, &phone(), Uuid::now_v7(), soda()).await);
        }
    }
    let last = succeeded(send(&cafe, &phone(), soda()).await);
    let listed = db::list_waiting_guest_orders(&pool().await, &cafe.waiter).await;
    let listed = listed.unwrap();
    assert_eq!(listed.len(), 100);
    assert_eq!(listed[99], last, "the newest, and still oldest first");
    let times: Vec<_> = listed.iter().map(|o| o["sent_at"].as_str()).collect();
    assert!(times.is_sorted());
}

/// Two phones after the last place: the sitting's lock lets one in.
#[tokio::test]
async fn v32_the_last_place_at_a_table_is_taken_once() {
    let cafe = cafe(210).await;
    let soda = || vec![dish(cafe.soda, 1)];
    for _ in 0..9 {
        sent(&cafe, &phone(), soda()).await;
    }
    let (one, two) = (phone(), phone());
    let (one, two) = tokio::join!(send(&cafe, &one, soda()), send(&cafe, &two, soda()));
    let (won, lost) = match &one.as_ref().unwrap().outcome {
        scanpay_tx::Outcome::Succeeded(_) => (one, two),
        scanpay_tx::Outcome::Refused(_) => (two, one),
    };
    succeeded(won);
    assert_eq!(refused(lost), "too_many_orders_waiting");
}

/// Review of PR 35: a guest who changed tables never orders at the old one.
#[tokio::test]
async fn v32_a_code_from_elsewhere_stops_a_seated_phones_order() {
    let cafe = cafe(220).await;
    let theirs = self::cafe(225).await;
    let (token, order) = seated(&cafe).await;
    let table = table(&cafe.owner, "Table 2").await;
    let moved = code(&cafe.owner, CodeFor::Table(table)).await;
    let menu = CodeFor::Menu {
        branch: theirs.branch,
    };
    let their_menu = code(&theirs.owner, menu).await;
    let soda = || vec![dish(cafe.soda, 1)];
    for elsewhere in [&moved, &theirs.code, &their_menu] {
        let id = Uuid::now_v7();
        for _ in 0..2 {
            let sent = send_as(elsewhere, &token, id, soda()).await;
            assert_eq!(refused(sent), "other_table_code");
        }
    }
    let orders = "SELECT count(*) FROM retail.restaurant_guest_orders WHERE organization_id = $1";
    assert_eq!(count(&cafe, orders).await, 1, "only the first");

    // Its own table's, its branch's menu, one replaced and one unknown don't.
    let menu = CodeFor::Menu {
        branch: cafe.branch,
    };
    let menu = code(&cafe.owner, menu).await;
    let new = code(&cafe.owner, CodeFor::Table(cafe.table)).await;
    for fine in [&new, &menu, &cafe.code, &"A".repeat(22)] {
        let sent = succeeded(send_as(fine, &token, Uuid::now_v7(), soda()).await);
        assert_eq!(sent["state"], "accepted");
    }
    assert_eq!(order_of(&cafe).await, Some(order));
    // What was sent before they moved is answered as it was.
    let id = Uuid::now_v7();
    let sent = succeeded(send_as(&new, &token, id, soda()).await);
    assert_eq!(succeeded(send_as(&moved, &token, id, soda()).await), sent);
}

#[tokio::test]
async fn v32_no_one_reaches_another_branch_or_organization() {
    let cafe = cafe(130).await;
    let theirs = self::cafe(135).await;
    let pool = pool().await;
    let order = sent(&cafe, &phone(), vec![dish(cafe.soda, 1)]).await;
    let sitting_id: Uuid =
        sqlx::query_scalar("SELECT sitting_id FROM retail.restaurant_guest_orders WHERE id = $1")
            .bind(order)
            .fetch_one(&mut superuser().await)
            .await
            .unwrap();

    // A till moved to a second branch of the same organization.
    let branch = Uuid::now_v7();
    let mut conn = superuser().await;
    sqlx::query(
        "INSERT INTO shared.branches \
         (id, organization_id, code, name, status, is_default, created_by_user_id, created_at, \
          version) \
         VALUES ($1, $2, 'B02', 'Second', 'active', false, $2, clock_timestamp(), 1)",
    )
    .bind(branch)
    .bind(cafe.org.as_uuid())
    .execute(&mut conn)
    .await
    .unwrap();
    let far = testing::seed_till(&options().await, cafe.org).await;
    sqlx::query("UPDATE retail.tills SET branch_ref = $1 WHERE id = $2")
        .bind(branch)
        .bind(far)
        .execute(&mut conn)
        .await
        .unwrap();
    let far_cashier = at_till(
        &pool,
        &member(cafe.org, 139, "cashier").await,
        cafe.org,
        far,
    )
    .await;
    for who in [&far_cashier, &theirs.host] {
        assert_eq!(refused(confirm(who, order).await), "guest_order_not_found");
        assert_eq!(
            refused(refuse(who, order, true).await),
            "guest_order_not_found"
        );
        let end = db::close_sitting(&pool, who, key(), "req", sitting_id, "x").await;
        assert_eq!(refused(end), "sitting_not_found");
        let all = refuse_all(who, sitting_id, true).await;
        assert_eq!(refused(all), "sitting_not_found");
        let waiting = db::list_waiting_guest_orders(&pool, who).await.unwrap();
        assert!(waiting.is_empty());
    }
    // Nor does another organization's dish, table, till or branch.
    let dish = send(&theirs, &phone(), vec![dish(cafe.soda, 1)]).await;
    assert_eq!(refused(dish), "product_not_found");
    let code_for = CodeFor::Table(cafe.table);
    let code = db::replace_table_code(&pool, &theirs.owner, key(), "req", code_for).await;
    assert_eq!(refused(code), "table_not_found");
    let code_for = CodeFor::Menu {
        branch: cafe.branch,
    };
    let code = db::replace_table_code(&pool, &theirs.owner, key(), "req", code_for).await;
    assert_eq!(refused(code), "branch_not_found");
    let till = cafe.till;
    for (owner, branch, want) in [
        (&theirs.owner, cafe.branch, "branch_not_found"),
        (&theirs.owner, theirs.branch, "till_not_found"),
        (&cafe.owner, branch, "till_not_found"),
    ] {
        let set = set(owner, branch, 1, GuestSetting::Order { till }).await;
        assert_eq!(refused(set), want);
    }
    let codes = db::list_table_codes(&pool, &theirs.owner, cafe.branch).await;
    assert!(codes.unwrap().is_empty());
}

#[tokio::test]
async fn v32_settings_start_off_and_change_by_version_and_permission() {
    let cafe = cafe(140).await;
    let pool = pool().await;
    let conflict = set(&cafe.owner, cafe.branch, 0, GuestSetting::Off).await;
    assert_eq!(refused(conflict), "version_conflict");
    let menu = succeeded(set(&cafe.owner, cafe.branch, 1, GuestSetting::Menu).await);
    assert_eq!(menu["mode"], "menu");
    assert_eq!(menu["till_id"], Value::Null);
    assert_eq!(menu["version"], 2);
    let all = db::list_guest_settings(&pool, &cafe.owner).await.unwrap();
    assert_eq!(all, vec![menu]);

    let cashier = signed_in(&pool, &member(cafe.org, 143, "cashier").await, cafe.org).await;
    assert!(
        set(&cashier, cafe.branch, 2, GuestSetting::Off)
            .await
            .is_err()
    );
    assert!(
        db::replace_table_code(&pool, &cashier, key(), "req", CodeFor::Table(cafe.table))
            .await
            .is_err()
    );
    assert!(db::list_guest_settings(&pool, &cashier).await.is_err());
    assert!(
        db::list_table_codes(&pool, &cashier, cafe.branch)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn v32_the_menu_says_what_is_sold_today_and_whether_the_table_can_order() {
    let cafe = cafe(150).await;
    let pool = pool().await;
    let read = async |code: &str| {
        let code = find_table_code(&pool, &code.parse().unwrap()).await;
        db::read_guest_menu(&pool, &code.unwrap().unwrap()).await
    };
    succeeded(
        db::take_dish_off_today(
            &pool,
            &cafe.owner,
            key(),
            "req",
            cafe.bream,
            Some(cafe.branch),
        )
        .await,
    );
    let menu = read(&cafe.code).await.unwrap();
    assert_eq!(menu["table_name"], "Table 1");
    assert_eq!(menu["ordering"], "open");
    let off: Vec<_> = menu["dishes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| (d["name"].as_str().unwrap(), d["off_today"] == true))
        .collect();
    assert_eq!(off, [("Bream", true), ("Soda", false)]);
    let board = code(
        &cafe.owner,
        CodeFor::Menu {
            branch: cafe.branch,
        },
    )
    .await;
    let board_menu = read(&board).await.unwrap();
    assert_eq!(board_menu["ordering"], "menu_only");
    assert_eq!(board_menu["table_name"], Value::Null);

    let order = Uuid::now_v7();
    succeeded(db::open_order(&pool, &cafe.host, "req", order, Some(cafe.table)).await);
    assert_eq!(
        read(&cafe.code).await.unwrap()["ordering"],
        "served_by_staff"
    );
    succeeded(db::cancel_order(&pool, &cafe.host, key(), "req", order, "left").await);
    succeeded(
        db::close_till_session(&pool, &cafe.host, key(), "req", cafe.session, k(10_000)).await,
    );
    assert_eq!(read(&cafe.code).await.unwrap()["ordering"], "closed");
    succeeded(set(&cafe.owner, cafe.branch, 1, GuestSetting::Off).await);
    assert!(matches!(
        read(&cafe.code).await,
        Err(CommandError::Refused("guest_menu_off"))
    ));
}

#[tokio::test]
async fn v32_an_organization_no_longer_a_restaurant_is_refused_everywhere() {
    let cafe = cafe(160).await;
    let pool = pool().await;
    let token = phone();
    let order = sent(&cafe, &token, vec![dish(cafe.soda, 1)]).await;
    testing::clear_product(&options().await, cafe.org).await;
    testing::seed_product(&options().await, cafe.org, Product::Retail).await;
    let guest = authenticate_guest(&pool, &token).await.unwrap().unwrap();
    let share = ShareRequest::Equal(2);
    let scanned = find_table_code(&pool, &cafe.code.parse().unwrap()).await;
    for answer in [
        send(&cafe, &token, vec![dish(cafe.soda, 1)]).await,
        send(&cafe, &phone(), vec![dish(cafe.soda, 1)]).await,
        confirm(&cafe.host, order).await,
        refuse(&cafe.host, order, false).await,
        db::hold_guest_share(&pool, guest, key(), "req", share, true).await,
        set(&cafe.owner, cafe.branch, 1, GuestSetting::Off).await,
        db::replace_table_code(&pool, &cafe.owner, key(), "req", CodeFor::Table(cafe.table)).await,
        db::close_sitting(&pool, &cafe.host, key(), "req", guest.sitting_id(), "x").await,
        refuse_all(&cafe.host, guest.sitting_id(), false).await,
    ] {
        assert_eq!(refused(answer), "product_not_enabled");
    }
    for answer in [
        db::read_guest_menu(&pool, &scanned.unwrap().unwrap())
            .await
            .err(),
        db::read_guest_sitting(&pool, guest).await.err(),
        db::list_waiting_guest_orders(&pool, &cafe.host).await.err(),
        db::list_guest_settings(&pool, &cafe.owner).await.err(),
        db::list_table_codes(&pool, &cafe.owner, cafe.branch)
            .await
            .err(),
    ] {
        assert!(
            matches!(answer, Some(CommandError::Refused("product_not_enabled"))),
            "{answer:?}"
        );
    }
}

/// What no guest may do is not theirs to ask: every write a guest makes is
/// audited as the phone's, and none is a payment.
#[tokio::test]
async fn v32_a_guests_writes_are_audited_as_the_phones() {
    let cafe = cafe(170).await;
    let (token, _) = seated(&cafe).await;
    let guest = authenticate_guest(&pool().await, &token)
        .await
        .unwrap()
        .unwrap();
    let actors: Vec<(String, Option<String>)> = sqlx::query_as(
        "SELECT actor_kind, actor_ref::text FROM shared.audit_records \
         WHERE organization_id = $1 AND action = 'send_guest_order'",
    )
    .bind(cafe.org.as_uuid())
    .fetch_all(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(actors.len(), 1);
    assert_eq!(actors[0].0, "guest", "{actors:?}, {}", guest.phone_id());
}
