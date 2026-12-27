//! V5 (decided 26 Dec 2026; the ticket rules chosen by Mwapsam 27 Dec 2026):
//! Restaurant kitchen tickets. Any cashier at the order's till sends it; a
//! ticket holds what changed since the last one (new, changed and removed
//! lines, each with its modifiers by name), numbered per order and fed per
//! branch in order. Cutting a line the kitchen has (removing it, or lowering
//! its quantity below what was sent) needs someone at the till holding
//! `till.manage` and a reason. Billing doesn't depend on tickets. Against
//! real PostgreSQL with the real roles.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL`. Uses `scanpay_retail_restaurant_kitchen_tickets_test`.

use scanpay_retail::{db, domain::restaurant_modifier::ModifierName};
use scanpay_tx::{Cashier, CommandError, Completed, SignedIn, testing};
use scanpay_types::{OrganizationId, Product};
use serde_json::Value;
use uuid::Uuid;

mod common;
use common::{
    at_till, k, key, member, options, pool, product, refused, signed_in, succeeded, superuser,
    user, uuid,
};

struct Kitchen {
    org: OrganizationId,
    owner: SignedIn,
    /// The cashier who opened the till session.
    waiter: Cashier,
    /// A Manager signed in at the same till.
    manager: Cashier,
    burger: Uuid,
    soda: Uuid,
}

async fn kitchen(n: u32, product_kind: Product) -> Kitchen {
    let pool = pool().await;
    let options = options().await;
    let owner_user = user(n).await;
    let org = testing::seed_organization(&options, owner_user.user_id, "active").await;
    testing::seed_product(&options, org, product_kind).await;
    let till = testing::seed_till(&options, org).await;
    let cashier = member(org, n + 1, "cashier").await;
    let manager = member(org, n + 2, "manager").await;
    let waiter = at_till(&pool, &cashier, org, till).await;
    if product_kind == Product::Restaurant {
        succeeded(db::open_till_session(&pool, &waiter, key(), "req", till, k(0)).await);
    }
    Kitchen {
        org,
        owner: signed_in(&pool, &owner_user, org).await,
        waiter,
        manager: at_till(&pool, &manager, org, till).await,
        burger: product(org, "Burger", 5_000).await,
        soda: product(org, "Soda", 1_000).await,
    }
}

async fn open(kitchen: &Kitchen) -> Uuid {
    let order = Uuid::now_v7();
    succeeded(db::open_order(&pool().await, &kitchen.waiter, "req", order, None).await);
    order
}

async fn add(kitchen: &Kitchen, order: Uuid, product: Uuid, quantity: u32, modifiers: &[Uuid]) {
    succeeded(
        db::add_order_line_with_modifiers(
            &pool().await,
            &kitchen.waiter,
            key(),
            "req",
            order,
            product,
            quantity,
            modifiers,
        )
        .await,
    );
}

async fn send(who: &Cashier, order: Uuid) -> Result<Completed, CommandError> {
    db::send_order(&pool().await, who, key(), "req", order).await
}

async fn modifier(who: &SignedIn, name: &str, change: i64) -> Uuid {
    uuid(
        &succeeded(
            db::create_modifier(
                &pool().await,
                who,
                key(),
                "req",
                &ModifierName::parse(name).unwrap(),
                change,
            )
            .await,
        ),
        "modifier_id",
    )
}

async fn set_quantity(
    who: &Cashier,
    order: Uuid,
    line_no: i16,
    quantity: u32,
    reason: Option<&str>,
) -> Result<Completed, CommandError> {
    db::set_order_line_quantity_with_reason(
        &pool().await,
        who,
        key(),
        "req",
        order,
        line_no,
        quantity,
        reason,
    )
    .await
}

async fn remove(
    who: &Cashier,
    order: Uuid,
    line_no: i16,
    reason: Option<&str>,
) -> Result<Completed, CommandError> {
    db::remove_order_line_with_reason(&pool().await, who, key(), "req", order, line_no, reason)
        .await
}

/// A ticket line as (line, change, quantity, previous quantity).
fn summary(ticket: &Value) -> Vec<(i64, String, Option<i64>, Option<i64>)> {
    ticket["lines"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| {
            (
                l["line_no"].as_i64().unwrap(),
                l["change"].as_str().unwrap().to_owned(),
                l["quantity"].as_i64(),
                l["previous_quantity"].as_i64(),
            )
        })
        .collect()
}

fn names(list: &Value) -> Vec<String> {
    list.as_array()
        .unwrap()
        .iter()
        .map(|m| m["name"].as_str().unwrap().to_owned())
        .collect()
}

#[tokio::test]
async fn v5_a_ticket_holds_what_changed_since_the_last_one() {
    let kitchen = kitchen(100, Product::Restaurant).await;
    let cheese = modifier(&kitchen.owner, "Extra cheese", 500).await;
    let order = open(&kitchen).await;
    add(&kitchen, order, kitchen.burger, 2, &[]).await;
    add(&kitchen, order, kitchen.burger, 1, &[cheese]).await;
    add(&kitchen, order, kitchen.soda, 1, &[]).await;
    // Line 3 never reaches the kitchen.
    succeeded(remove(&kitchen.waiter, order, 3, None).await);

    let first = succeeded(send(&kitchen.waiter, order).await);
    assert_eq!(first["order_id"], order.to_string());
    assert_eq!(first["ticket_no"], 1);
    assert_eq!(first["feed_no"], 1);
    assert_eq!(first["call_number"], 1);
    assert_eq!(
        summary(&first),
        vec![
            (1, "new".into(), Some(2), None),
            (2, "new".into(), Some(1), None)
        ]
    );
    assert_eq!(first["lines"][0]["product_name"], "Burger");
    assert_eq!(names(&first["lines"][1]["modifiers"]), vec!["Extra cheese"]);
    assert!(first["lines"][1]["previous_modifiers"].is_null());
    assert_eq!(
        refused(send(&kitchen.waiter, order).await),
        "nothing_to_send"
    );

    succeeded(set_quantity(&kitchen.waiter, order, 1, 3, None).await);
    succeeded(
        db::set_order_line_modifiers(&pool().await, &kitchen.waiter, key(), "req", order, 2, &[])
            .await,
    );
    add(&kitchen, order, kitchen.soda, 2, &[]).await;
    let second = succeeded(send(&kitchen.waiter, order).await);
    assert_eq!(second["ticket_no"], 2);
    assert_eq!(second["feed_no"], 2);
    assert_eq!(
        summary(&second),
        vec![
            (1, "changed".into(), Some(3), Some(2)),
            (2, "changed".into(), Some(1), Some(1)),
            (4, "new".into(), Some(2), None),
        ]
    );
    assert!(names(&second["lines"][1]["modifiers"]).is_empty());
    assert_eq!(
        names(&second["lines"][1]["previous_modifiers"]),
        vec!["Extra cheese"]
    );

    let listed = db::list_order_tickets(&pool().await, &kitchen.waiter, order)
        .await
        .unwrap()
        .unwrap();
    let tickets = listed["tickets"].as_array().unwrap();
    assert_eq!(tickets.len(), 2);
    assert_eq!(tickets[0], first);
    assert_eq!(tickets[1], second);
}

#[tokio::test]
async fn v5_a_send_retried_with_its_key_returns_the_same_ticket() {
    let kitchen = kitchen(110, Product::Restaurant).await;
    let order = open(&kitchen).await;
    add(&kitchen, order, kitchen.burger, 1, &[]).await;
    let pool = pool().await;
    let same = key();
    let first = db::send_order(&pool, &kitchen.waiter, same, "req", order)
        .await
        .unwrap();
    let again = db::send_order(&pool, &kitchen.waiter, same, "req", order)
        .await
        .unwrap();
    assert!(again.replayed);
    assert_eq!(first.outcome, again.outcome);
}

#[tokio::test]
async fn v5_cutting_a_line_the_kitchen_has_needs_till_manage_and_a_reason() {
    let kitchen = kitchen(120, Product::Restaurant).await;
    let order = open(&kitchen).await;
    add(&kitchen, order, kitchen.burger, 3, &[]).await;
    add(&kitchen, order, kitchen.soda, 1, &[]).await;
    succeeded(send(&kitchen.waiter, order).await);
    add(&kitchen, order, kitchen.soda, 1, &[]).await;

    // A line not yet sent is removed freely; a raise is anyone's.
    succeeded(remove(&kitchen.waiter, order, 3, None).await);
    succeeded(set_quantity(&kitchen.waiter, order, 1, 4, None).await);
    // Back down to what the kitchen has is not a cut.
    succeeded(set_quantity(&kitchen.waiter, order, 1, 3, None).await);

    assert_eq!(
        refused(set_quantity(&kitchen.waiter, order, 1, 2, Some("sent back")).await),
        "not_permitted"
    );
    assert_eq!(
        refused(remove(&kitchen.waiter, order, 2, Some("spilled")).await),
        "not_permitted"
    );
    assert_eq!(
        refused(set_quantity(&kitchen.manager, order, 1, 2, None).await),
        "reason_required"
    );
    assert_eq!(
        refused(remove(&kitchen.manager, order, 2, None).await),
        "reason_required"
    );
    succeeded(set_quantity(&kitchen.manager, order, 1, 2, Some("one sent back")).await);
    succeeded(remove(&kitchen.manager, order, 2, Some("spilled")).await);

    let ticket = succeeded(send(&kitchen.waiter, order).await);
    assert_eq!(
        summary(&ticket),
        vec![
            (1, "changed".into(), Some(2), Some(3)),
            (2, "removed".into(), None, Some(1)),
        ]
    );
    assert_eq!(ticket["lines"][0]["reason"], "one sent back");
    assert_eq!(ticket["lines"][1]["reason"], "spilled");
    assert_eq!(names(&ticket["lines"][1]["previous_modifiers"]).len(), 0);
}

#[tokio::test]
async fn v5_the_branch_feed_lists_tickets_after_a_number_in_order() {
    let kitchen = kitchen(130, Product::Restaurant).await;
    let pool = pool().await;
    let first = open(&kitchen).await;
    add(&kitchen, first, kitchen.burger, 1, &[]).await;
    let second = open(&kitchen).await;
    add(&kitchen, second, kitchen.soda, 2, &[]).await;
    succeeded(send(&kitchen.waiter, first).await);
    succeeded(send(&kitchen.waiter, second).await);
    add(&kitchen, first, kitchen.soda, 1, &[]).await;
    succeeded(send(&kitchen.waiter, first).await);

    let feed_no = |page: &Value| -> Vec<i64> {
        page["tickets"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["feed_no"].as_i64().unwrap())
            .collect()
    };
    // A kitchen screen on another till of the branch reads it too.
    let options = options().await;
    let screen_till = testing::seed_till(&options, kitchen.org).await;
    let cook = member(kitchen.org, 133, "cashier").await;
    let screen = at_till(&pool, &cook, kitchen.org, screen_till).await;
    let all = db::kitchen_feed(&pool, &screen, 0, 100).await.unwrap();
    assert_eq!(feed_no(&all), vec![1, 2, 3]);
    assert_eq!(all["tickets"][1]["order_id"], second.to_string());
    let after = db::kitchen_feed(&pool, &screen, 1, 1).await.unwrap();
    assert_eq!(feed_no(&after), vec![2]);
    let none = db::kitchen_feed(&pool, &screen, 3, 100).await.unwrap();
    assert!(feed_no(&none).is_empty());

    // A till in another branch has its own feed.
    let branch = Uuid::now_v7();
    let mut conn = superuser().await;
    sqlx::query(
        "INSERT INTO shared.branches \
         (id, organization_id, code, name, status, is_default, created_by_user_id, created_at, \
          version) \
         VALUES ($1, $2, 'B02', 'Second', 'active', false, $2, clock_timestamp(), 1)",
    )
    .bind(branch)
    .bind(kitchen.org.as_uuid())
    .execute(&mut conn)
    .await
    .unwrap();
    let far_till = testing::seed_till(&options, kitchen.org).await;
    sqlx::query("UPDATE retail.tills SET branch_ref = $1 WHERE id = $2")
        .bind(branch)
        .bind(far_till)
        .execute(&mut conn)
        .await
        .unwrap();
    let far_cook = member(kitchen.org, 134, "cashier").await;
    let far = at_till(&pool, &far_cook, kitchen.org, far_till).await;
    let theirs = db::kitchen_feed(&pool, &far, 0, 100).await.unwrap();
    assert!(feed_no(&theirs).is_empty());
}

#[tokio::test]
async fn v5_a_cancelled_order_is_never_sent_but_a_billed_one_is() {
    let kitchen = kitchen(140, Product::Restaurant).await;
    let pool = pool().await;
    let order = open(&kitchen).await;
    add(&kitchen, order, kitchen.burger, 1, &[]).await;
    succeeded(db::cancel_order(&pool, &kitchen.waiter, key(), "req", order, "left").await);
    assert_eq!(
        refused(send(&kitchen.waiter, order).await),
        "order_cancelled"
    );

    // Billing doesn't wait for the kitchen, and the kitchen still gets it.
    let billed = open(&kitchen).await;
    add(&kitchen, billed, kitchen.soda, 1, &[]).await;
    succeeded(db::produce_bill(&pool, &kitchen.waiter, key(), "req", billed).await);
    let ticket = succeeded(send(&kitchen.waiter, billed).await);
    assert_eq!(summary(&ticket), vec![(1, "new".into(), Some(1), None)]);
}

#[tokio::test]
async fn v5_an_order_is_sent_and_read_at_its_till_only() {
    let kitchen = kitchen(150, Product::Restaurant).await;
    let pool = pool().await;
    let order = open(&kitchen).await;
    add(&kitchen, order, kitchen.burger, 1, &[]).await;
    let options = options().await;
    let other_till = testing::seed_till(&options, kitchen.org).await;
    let elsewhere_user = member(kitchen.org, 153, "cashier").await;
    let elsewhere = at_till(&pool, &elsewhere_user, kitchen.org, other_till).await;
    assert_eq!(refused(send(&elsewhere, order).await), "order_not_found");
    assert_eq!(
        refused(send(&kitchen.waiter, Uuid::now_v7()).await),
        "order_not_found"
    );
    assert!(
        db::list_order_tickets(&pool, &elsewhere, order)
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn v5_tickets_are_refused_outside_restaurant() {
    let shop = kitchen(160, Product::Retail).await;
    let pool = pool().await;
    assert_eq!(
        refused(send(&shop.waiter, Uuid::now_v7()).await),
        "product_not_enabled"
    );
    assert!(matches!(
        db::kitchen_feed(&pool, &shop.waiter, 0, 10).await,
        Err(CommandError::Refused("product_not_enabled"))
    ));
    assert!(matches!(
        db::list_order_tickets(&pool, &shop.waiter, Uuid::now_v7()).await,
        Err(CommandError::Refused("product_not_enabled"))
    ));
}

// V5 (decided by Mwapsam 27 Dec 2026): cancelling an order the kitchen has
// seen sends one last ticket, marked `cancel` with the reason, removing
// every line the kitchen has against what it had; an order the kitchen never
// saw gets none. A member cancelling from the workspace tells it too.

async fn tickets(who: &Cashier, order: Uuid) -> Vec<Value> {
    db::list_order_tickets(&pool().await, who, order)
        .await
        .unwrap()
        .unwrap()["tickets"]
        .as_array()
        .unwrap()
        .clone()
}

#[tokio::test]
async fn v5_cancelling_an_order_the_kitchen_has_sends_a_cancel_ticket() {
    let kitchen = kitchen(170, Product::Restaurant).await;
    let pool = pool().await;
    let order = open(&kitchen).await;
    add(&kitchen, order, kitchen.burger, 2, &[]).await;
    add(&kitchen, order, kitchen.soda, 1, &[]).await;
    succeeded(send(&kitchen.waiter, order).await);
    succeeded(set_quantity(&kitchen.waiter, order, 1, 3, None).await);
    add(&kitchen, order, kitchen.soda, 4, &[]).await;

    let key = key();
    let cancelled =
        succeeded(db::cancel_order(&pool, &kitchen.waiter, key, "req", order, "guest left").await);
    assert_eq!(cancelled["status"], "cancelled");
    let again =
        succeeded(db::cancel_order(&pool, &kitchen.waiter, key, "req", order, "guest left").await);
    assert_eq!(again, cancelled);

    let all = tickets(&kitchen.waiter, order).await;
    assert_eq!(all.len(), 2, "one cancel ticket, even after a retry");
    assert_eq!(all[0]["kind"], "send");
    assert_eq!(all[0]["cancel_reason"], Value::Null);
    let last = &all[1];
    assert_eq!(last["kind"], "cancel");
    assert_eq!(last["cancel_reason"], "guest left");
    assert_eq!(last["ticket_no"], 2);
    assert_eq!(
        summary(last),
        vec![
            (1, "removed".into(), None, Some(2)),
            (2, "removed".into(), None, Some(1)),
        ],
        "what the kitchen had; line 3 never reached it"
    );
    let feed = db::kitchen_feed(&pool, &kitchen.waiter, 0, 100)
        .await
        .unwrap();
    let kinds: Vec<&str> = feed["tickets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["kind"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, vec!["send", "cancel"]);
}

#[tokio::test]
async fn v5_an_order_the_kitchen_never_saw_or_no_longer_has_is_cancelled_without_a_ticket() {
    let kitchen = kitchen(180, Product::Restaurant).await;
    let pool = pool().await;
    let unseen = open(&kitchen).await;
    add(&kitchen, unseen, kitchen.burger, 1, &[]).await;
    succeeded(db::cancel_order(&pool, &kitchen.waiter, key(), "req", unseen, "left").await);
    assert!(tickets(&kitchen.waiter, unseen).await.is_empty());

    let emptied = open(&kitchen).await;
    add(&kitchen, emptied, kitchen.soda, 1, &[]).await;
    succeeded(send(&kitchen.waiter, emptied).await);
    succeeded(remove(&kitchen.manager, emptied, 1, Some("spilt")).await);
    succeeded(send(&kitchen.waiter, emptied).await);
    succeeded(db::cancel_order(&pool, &kitchen.waiter, key(), "req", emptied, "left").await);
    let all = tickets(&kitchen.waiter, emptied).await;
    assert_eq!(all.len(), 2, "the kitchen has nothing left to remove");
    assert!(all.iter().all(|t| t["kind"] == "send"));
}

#[tokio::test]
async fn v5_a_member_cancelling_from_the_workspace_tells_the_kitchen() {
    let kitchen = kitchen(190, Product::Restaurant).await;
    let pool = pool().await;
    let order = open(&kitchen).await;
    add(&kitchen, order, kitchen.burger, 1, &[]).await;
    succeeded(send(&kitchen.waiter, order).await);
    succeeded(
        db::cancel_order_as_member(&pool, &kitchen.owner, key(), "req", order, "stuck").await,
    );
    let all = tickets(&kitchen.waiter, order).await;
    assert_eq!(all[1]["kind"], "cancel");
    assert_eq!(all[1]["cancel_reason"], "stuck");
    assert_eq!(summary(&all[1]), vec![(1, "removed".into(), None, Some(1))]);
}
