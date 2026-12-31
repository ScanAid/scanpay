//! V5 (decided 26 Dec 2026): Restaurant modifiers. Owners and Managers keep
//! the organization's list (`catalogue.manage`): a name and a price change
//! of zero or more, retired for good. A cashier adds a line with up to 10 of
//! them, each once, priced as the list has them then; the line's unit price
//! is its product's price plus their changes. A new record of the line
//! changes them, and a quantity change keeps them. A bill freezes them on its
//! lines; stock moves only the product. Against real PostgreSQL with the
//! real roles.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL`. Uses `scanpay_retail_restaurant_modifiers_test`.

use scanpay_retail::{
    db::{self, ProductReader},
    domain::{restaurant_bill::BillSplit, restaurant_modifier::ModifierName},
};
use scanpay_tx::{Cashier, CommandError, Completed, SignedIn, testing};
use scanpay_types::{OrganizationId, Product};
use serde_json::Value;
use uuid::Uuid;

mod common;
use common::{
    at_till, k, key, member, on_hand, options, pool, product, refused, signed_in, succeeded, user,
    uuid,
};

struct Kitchen {
    org: OrganizationId,
    owner: SignedIn,
    manager: SignedIn,
    /// A cashier member, signed in with their own token.
    cashier_member: SignedIn,
    /// The same cashier at the till.
    waiter: Cashier,
    burger: Uuid,
}

async fn kitchen(n: u32) -> Kitchen {
    let pool = pool().await;
    let options = options().await;
    let owner_user = user(n).await;
    let org = testing::seed_organization(&options, owner_user.user_id, "active").await;
    testing::seed_product(&options, org, Product::Restaurant).await;
    let till = testing::seed_till(&options, org).await;
    let manager = member(org, n + 1, "manager").await;
    let cashier = member(org, n + 2, "cashier").await;
    let waiter = at_till(&pool, &cashier, org, till).await;
    succeeded(db::open_till_session(&pool, &waiter, key(), "req", till, k(0)).await);
    Kitchen {
        org,
        owner: signed_in(&pool, &owner_user, org).await,
        manager: signed_in(&pool, &manager, org).await,
        cashier_member: signed_in(&pool, &cashier, org).await,
        waiter,
        burger: product(org, "Burger", 5_000).await,
    }
}

async fn create(who: &SignedIn, name: &str, change: i64) -> Result<Completed, CommandError> {
    db::create_modifier(
        &pool().await,
        who,
        key(),
        "req",
        &ModifierName::parse(name).unwrap(),
        change,
    )
    .await
}

async fn modifier(who: &SignedIn, name: &str, change: i64) -> Uuid {
    uuid(&succeeded(create(who, name, change).await), "modifier_id")
}

async fn retire(who: &SignedIn, id: Uuid, version: i32) -> Result<Completed, CommandError> {
    db::retire_modifier(&pool().await, who, key(), "req", id, version).await
}

async fn open(kitchen: &Kitchen) -> Uuid {
    let order = Uuid::now_v7();
    succeeded(db::open_order(&pool().await, &kitchen.waiter, "req", order, None).await);
    order
}

async fn add(
    kitchen: &Kitchen,
    order: Uuid,
    quantity: u32,
    modifiers: &[Uuid],
) -> Result<Completed, CommandError> {
    db::add_order_line_with_modifiers(
        &pool().await,
        &kitchen.waiter,
        key(),
        "req",
        order,
        kitchen.burger,
        quantity,
        modifiers,
    )
    .await
}

async fn line(kitchen: &Kitchen, order: Uuid, line_no: usize) -> Value {
    db::get_order(&pool().await, &kitchen.waiter, order)
        .await
        .unwrap()
        .unwrap()["lines"][line_no - 1]
        .clone()
}

fn names(line: &Value) -> Vec<String> {
    line["modifiers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["name"].as_str().unwrap().to_owned())
        .collect()
}

#[tokio::test]
async fn v5_owners_and_managers_keep_the_modifier_list_and_retiring_is_final() {
    let kitchen = kitchen(900).await;
    let cheese = succeeded(create(&kitchen.owner, "Extra cheese", 500).await);
    assert_eq!(cheese["name"], "Extra cheese");
    assert_eq!(cheese["price_change_minor"], 500);
    assert_eq!(cheese["status"], "active");
    assert_eq!(cheese["version"], 1);
    let cheese_id = uuid(&cheese, "modifier_id");
    assert_eq!(
        refused(create(&kitchen.manager, "EXTRA CHEESE", 700).await),
        "modifier_name_taken"
    );
    modifier(&kitchen.manager, "No onion", 0).await;
    assert!(
        matches!(
            create(&kitchen.cashier_member, "Gravy", 300).await,
            Err(CommandError::Refused("not_permitted"))
        ),
        "a cashier doesn't keep the list"
    );

    assert_eq!(
        refused(retire(&kitchen.owner, cheese_id, 7).await),
        "version_conflict"
    );
    let retired = succeeded(retire(&kitchen.owner, cheese_id, 1).await);
    assert_eq!(retired["status"], "retired");
    assert_eq!(retired["version"], 2);
    assert_eq!(
        refused(retire(&kitchen.owner, cheese_id, 2).await),
        "modifier_retired"
    );
    assert_eq!(
        refused(retire(&kitchen.owner, Uuid::now_v7(), 1).await),
        "modifier_not_found"
    );
    // A retired name can be used again.
    modifier(&kitchen.owner, "Extra cheese", 600).await;

    let pool = pool().await;
    let all = db::list_modifiers(&pool, ProductReader::Member(&kitchen.cashier_member), false)
        .await
        .unwrap();
    assert_eq!(all["modifiers"].as_array().unwrap().len(), 3);
    let active = db::list_modifiers(&pool, ProductReader::Terminal(&kitchen.waiter), true)
        .await
        .unwrap();
    let active = active["modifiers"].as_array().unwrap();
    assert_eq!(active.len(), 2, "the till sees what it can choose");
    assert!(active.iter().all(|m| m["status"] == "active"));
}

#[tokio::test]
async fn v5_a_line_takes_modifiers_priced_as_the_list_has_them() {
    let kitchen = kitchen(910).await;
    let cheese = modifier(&kitchen.owner, "Extra cheese", 500).await;
    let onion = modifier(&kitchen.owner, "No onion", 0).await;
    let order = open(&kitchen).await;
    let added = succeeded(add(&kitchen, order, 2, &[cheese, onion]).await);
    assert_eq!(added["total_minor"], 11_000);
    let first = line(&kitchen, order, 1).await;
    assert_eq!(first["base_price_minor"], 5_000);
    assert_eq!(first["unit_price_minor"], 5_500);
    assert_eq!(names(&first), ["Extra cheese", "No onion"]);
    assert_eq!(first["modifiers"][0]["price_change_minor"], 500);
    assert_eq!(uuid(&first["modifiers"][0], "modifier_id"), cheese);

    // Retiring the cheese leaves the line as it was, and no new line takes it.
    succeeded(retire(&kitchen.owner, cheese, 1).await);
    assert_eq!(
        names(&line(&kitchen, order, 1).await),
        ["Extra cheese", "No onion"]
    );
    assert_eq!(
        refused(add(&kitchen, order, 1, &[cheese]).await),
        "modifier_not_found"
    );
    assert_eq!(
        refused(add(&kitchen, order, 1, &[Uuid::now_v7()]).await),
        "modifier_not_found"
    );
    assert_eq!(
        refused(add(&kitchen, order, 1, &[onion, onion]).await),
        "modifier_repeated"
    );
    let eleven: Vec<Uuid> = (0..11).map(|_| Uuid::now_v7()).collect();
    assert_eq!(
        refused(add(&kitchen, order, 1, &eleven).await),
        "too_many_modifiers"
    );
    // A plain line has none.
    succeeded(add(&kitchen, order, 1, &[]).await);
    let plain = line(&kitchen, order, 2).await;
    assert_eq!(plain["unit_price_minor"], 5_000);
    assert!(plain["modifiers"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn v5_a_lines_modifiers_change_by_a_new_record_and_a_quantity_change_keeps_them() {
    let kitchen = kitchen(920).await;
    let pool = pool().await;
    let cheese = modifier(&kitchen.owner, "Extra cheese", 500).await;
    let onion = modifier(&kitchen.owner, "No onion", 0).await;
    let order = open(&kitchen).await;
    succeeded(add(&kitchen, order, 1, &[cheese]).await);

    let changed = succeeded(
        db::set_order_line_modifiers(&pool, &kitchen.waiter, key(), "req", order, 1, &[onion])
            .await,
    );
    assert_eq!(changed["total_minor"], 5_000);
    assert_eq!(names(&line(&kitchen, order, 1).await), ["No onion"]);
    succeeded(db::set_order_line_quantity(&pool, &kitchen.waiter, key(), "req", order, 1, 3).await);
    let kept = line(&kitchen, order, 1).await;
    assert_eq!(kept["quantity"], 3);
    assert_eq!(names(&kept), ["No onion"], "a quantity change keeps them");
    succeeded(
        db::set_order_line_modifiers(&pool, &kitchen.waiter, key(), "req", order, 1, &[]).await,
    );
    assert!(names(&line(&kitchen, order, 1).await).is_empty());
    assert_eq!(
        refused(
            db::set_order_line_modifiers(&pool, &kitchen.waiter, key(), "req", order, 9, &[onion])
                .await
        ),
        "line_not_found"
    );
}

#[tokio::test]
async fn v5_a_unit_with_its_modifiers_costs_at_most_k1_000_000() {
    let kitchen = kitchen(930).await;
    let gold = modifier(&kitchen.owner, "Gold leaf", 500).await;
    let dear = product(kitchen.org, "Wagyu", 99_999_600).await;
    let order = open(&kitchen).await;
    assert_eq!(
        refused(
            db::add_order_line_with_modifiers(
                &pool().await,
                &kitchen.waiter,
                key(),
                "req",
                order,
                dear,
                1,
                &[gold],
            )
            .await
        ),
        "unit_price_too_high"
    );
}

#[tokio::test]
async fn v5_a_bill_freezes_each_lines_modifiers_and_stock_moves_only_the_product() {
    let kitchen = kitchen(940).await;
    let pool = pool().await;
    succeeded(
        db::start_stock_tracking(&pool, &kitchen.owner, key(), "req", kitchen.burger, 10).await,
    );
    let cheese = modifier(&kitchen.owner, "Extra cheese", 500).await;
    let order = open(&kitchen).await;
    succeeded(add(&kitchen, order, 2, &[cheese]).await);
    succeeded(add(&kitchen, order, 1, &[]).await);

    let bills = succeeded(
        db::produce_split_bill(
            &pool,
            &kitchen.waiter,
            key(),
            "req",
            order,
            BillSplit::Lines(vec![vec![1], vec![2]]),
        )
        .await,
    );
    let first = &bills["bills"][0];
    assert_eq!(first["total_minor"], 11_000);
    let bill_line = &first["lines"][0];
    assert_eq!(bill_line["base_price_minor"], 5_000);
    assert_eq!(bill_line["unit_price_minor"], 5_500);
    assert_eq!(bill_line["line_total_minor"], 11_000);
    assert_eq!(bill_line["modifiers"][0]["name"], "Extra cheese");
    assert_eq!(bills["bills"][1]["total_minor"], 5_000);

    for bill in bills["bills"].as_array().unwrap() {
        let id = uuid(bill, "bill_id");
        let total = bill["total_minor"].as_i64().unwrap();
        let cash = scanpay_retail::domain::sale::TenderIntent {
            payable: k(total),
            amount: None,
            kind: scanpay_retail::domain::sale::TenderKind::Cash {
                received: k(total),
                change: k(0),
            },
        };
        succeeded(db::tender_bill(&pool, &kitchen.waiter, key(), "req", id, cash, false).await);
    }
    assert_eq!(on_hand(kitchen.org, kitchen.burger).await, 7);
}

#[tokio::test]
async fn v5_modifiers_are_refused_outside_restaurant() {
    let kitchen = kitchen(950).await;
    let cheese = modifier(&kitchen.owner, "Extra cheese", 500).await;
    testing::seed_product(&options().await, kitchen.org, Product::Retail).await;
    assert_eq!(
        refused(create(&kitchen.owner, "Gravy", 300).await),
        "product_not_enabled"
    );
    assert_eq!(
        refused(retire(&kitchen.owner, cheese, 1).await),
        "product_not_enabled"
    );
    assert!(matches!(
        db::list_modifiers(&pool().await, ProductReader::Member(&kitchen.owner), false).await,
        Err(CommandError::Refused("product_not_enabled"))
    ));
}

/// Retiring a modifier leaves the lines that carry it alone, and they still
/// change: a guest who ordered it can have two (found 31 Dec 2026; migration
/// `20261231000001`). Choosing the line's modifiers again, it is gone.
#[tokio::test]
async fn v5_a_line_with_a_modifier_retired_since_keeps_it_when_its_quantity_changes() {
    let kitchen = kitchen(1_990).await;
    let pool = pool().await;
    let cheese = succeeded(
        db::create_modifier(
            &pool,
            &kitchen.owner,
            key(),
            "req",
            &ModifierName::parse("Cheese").unwrap(),
            500,
        )
        .await,
    );
    let id = uuid(&cheese, "modifier_id");
    let order = Uuid::now_v7();
    succeeded(db::open_order(&pool, &kitchen.waiter, "req", order, None).await);
    succeeded(
        db::add_order_line_with_modifiers(
            &pool,
            &kitchen.waiter,
            key(),
            "req",
            order,
            kitchen.burger,
            1,
            &[id],
        )
        .await,
    );
    succeeded(db::retire_modifier(&pool, &kitchen.owner, key(), "req", id, 1).await);
    let two = async || {
        db::set_order_line_quantity(&pool, &kitchen.waiter, key(), "req", order, 1, 2).await
    };
    let changed = succeeded(two().await);
    assert_eq!(changed["lines"][0]["modifiers"][0]["name"], "Cheese");
    assert_eq!(changed["total_minor"], 11_000);
    // Its answers too, of which it has none to give.
    let answered = succeeded(
        db::set_order_line_choices(&pool, &kitchen.waiter, key(), "req", order, 1, &[]).await,
    );
    assert_eq!(answered["total_minor"], 11_000);
    assert_eq!(
        refused(
            db::set_order_line_modifiers(&pool, &kitchen.waiter, key(), "req", order, 1, &[id])
                .await
        ),
        "modifier_not_found"
    );
}
