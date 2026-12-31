//! V33 (decided 31 Dec 2026): the Restaurant menu. Owners and Managers
//! (`catalogue.manage`, from the workspace or at a till) keep groups, say
//! which group a dish is in and whether the kitchen or the bar makes it,
//! write the questions a waiter must ask, and take a dish off for the day in
//! one branch. A line answers its dish's questions; a bill and the kitchen
//! get the answers. Against real PostgreSQL with the real roles.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL`. Uses the shared retail test database.

use scanpay_retail::{
    db::{self, ProductEditor, ProductReader},
    domain::restaurant_menu::{DishSettings, MenuName, NewOption, Station},
};
use scanpay_tx::{Cashier, CommandError, Completed, SignedIn, testing};
use scanpay_types::{OrganizationId, Product};
use serde_json::Value;
use uuid::Uuid;

mod common;
use common::{
    at_till, k, key, member, options, pool, product, refused, signed_in, succeeded, superuser,
    user, uuid,
};

struct Place {
    org: OrganizationId,
    owner: SignedIn,
    manager: SignedIn,
    cashier_member: SignedIn,
    waiter: Cashier,
    /// The Manager, signed in at the same till.
    manager_at_till: Cashier,
    steak: Uuid,
}

async fn place(n: u32) -> Place {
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
    Place {
        org,
        owner: signed_in(&pool, &owner_user, org).await,
        manager: signed_in(&pool, &manager, org).await,
        cashier_member: signed_in(&pool, &cashier, org).await,
        waiter,
        manager_at_till: at_till(&pool, &manager, org, till).await,
        steak: product(org, "Steak", 10_000).await,
    }
}

fn name(raw: &str) -> MenuName {
    MenuName::item(raw).unwrap()
}

async fn new_group(
    who: impl Into<ProductEditor<'_>>,
    text: &str,
) -> Result<Completed, CommandError> {
    let text = MenuName::group(text).unwrap();
    db::create_menu_group(&pool().await, who, key(), "req", &text).await
}

async fn new_choice(
    who: &SignedIn,
    question: &str,
    options: &[(&str, i64)],
) -> Result<Completed, CommandError> {
    let options: Vec<NewOption> = options
        .iter()
        .map(|(text, change)| NewOption::new(text, *change).unwrap())
        .collect();
    db::create_choice(&pool().await, who, key(), "req", &name(question), &options).await
}

/// "How cooked?": Medium (K0) and Extra thick (+K20). The choice's id and
/// its options' ids.
async fn how_cooked(place: &Place) -> (Uuid, Uuid, Uuid) {
    let choice = succeeded(
        new_choice(
            &place.owner,
            "How cooked?",
            &[("Medium", 0), ("Extra thick", 2_000)],
        )
        .await,
    );
    (
        uuid(&choice, "choice_id"),
        uuid(&choice["options"][0], "option_id"),
        uuid(&choice["options"][1], "option_id"),
    )
}

fn settings(version: i32) -> DishSettings {
    DishSettings {
        version,
        group: None,
        station: Station::Kitchen,
        position: None,
        choices: vec![],
    }
}

async fn set(
    who: impl Into<ProductEditor<'_>>,
    dish: Uuid,
    settings: DishSettings,
) -> Result<Completed, CommandError> {
    db::set_menu_dish(&pool().await, who, key(), "req", dish, &settings).await
}

async fn asks(place: &Place, version: i32, choices: &[Uuid]) {
    succeeded(
        set(
            &place.owner,
            place.steak,
            DishSettings {
                choices: choices.to_vec(),
                ..settings(version)
            },
        )
        .await,
    );
}

async fn menu(place: &Place) -> Value {
    db::read_menu(&pool().await, ProductReader::Terminal(&place.waiter), None)
        .await
        .unwrap()
}

async fn open(place: &Place) -> Uuid {
    let order = Uuid::now_v7();
    succeeded(db::open_order(&pool().await, &place.waiter, "req", order, None).await);
    order
}

async fn add(place: &Place, order: Uuid, answers: &[Uuid]) -> Result<Completed, CommandError> {
    db::add_order_line_with_choices(
        &pool().await,
        &place.waiter,
        key(),
        "req",
        order,
        place.steak,
        2,
        &[],
        answers,
    )
    .await
}

#[tokio::test]
async fn v33_groups_are_kept_in_order_renamed_moved_and_retired_for_good() {
    let place = place(2_000).await;
    let grill = succeeded(new_group(&place.owner, "Grill").await);
    assert_eq!(
        (&grill["name"], &grill["position"]),
        (&"Grill".into(), &1.into())
    );
    // A Manager's PIN at the till is enough.
    let drinks = succeeded(new_group(&place.manager_at_till, "Drinks").await);
    assert_eq!(drinks["position"], 2);
    assert_eq!(
        refused(new_group(&place.manager, "GRILL").await),
        "menu_group_name_taken"
    );
    for who in [
        new_group(&place.cashier_member, "Mine").await,
        new_group(&place.waiter, "Mine").await,
    ] {
        assert_eq!(refused(who), "not_permitted");
    }

    let pool = pool().await;
    let id = uuid(&grill, "group_id");
    let change = async |version, text: Option<&str>, position| {
        let text = text.map(|t| MenuName::group(t).unwrap());
        db::update_menu_group(
            &pool,
            &place.owner,
            key(),
            "req",
            id,
            version,
            text.as_ref(),
            position,
        )
        .await
    };
    assert_eq!(
        refused(change(9, Some("From the grill"), None).await),
        "version_conflict"
    );
    assert_eq!(
        refused(change(1, Some("drinks"), None).await),
        "menu_group_name_taken"
    );
    // Its own name in other letters is not taken.
    succeeded(change(1, Some("GRILL"), None).await);
    let moved = succeeded(change(2, None, Some(5)).await);
    assert_eq!(
        (&moved["name"], &moved["position"]),
        (&"GRILL".into(), &5.into())
    );
    assert_eq!(menu(&place).await["groups"][0]["name"], "Drinks");

    let retire =
        async |version| db::retire_menu_group(&pool, &place.owner, key(), "req", id, version).await;
    assert_eq!(refused(retire(1).await), "version_conflict");
    succeeded(retire(3).await);
    assert_eq!(refused(retire(4).await), "menu_group_retired");
    assert_eq!(
        refused(change(4, None, Some(1)).await),
        "menu_group_retired"
    );
    assert_eq!(menu(&place).await["groups"].as_array().unwrap().len(), 1);
    succeeded(new_group(&place.owner, "Grill").await);
}

#[tokio::test]
async fn v33_a_dish_is_put_in_a_group_at_the_bar_with_its_questions() {
    let place = place(2_010).await;
    let group = uuid(
        &succeeded(new_group(&place.owner, "Grill").await),
        "group_id",
    );
    let (cooked, ..) = how_cooked(&place).await;
    let full = |version| DishSettings {
        group: Some(group),
        station: Station::Bar,
        choices: vec![cooked],
        ..settings(version)
    };
    assert_eq!(
        refused(set(&place.owner, place.steak, full(1)).await),
        "version_conflict"
    );
    let dish = succeeded(set(&place.owner, place.steak, full(0)).await);
    assert_eq!(uuid(&dish, "group_id"), group);
    assert_eq!(
        (&dish["station"], &dish["version"]),
        (&"bar".into(), &1.into())
    );
    assert_eq!(uuid_of(&dish["choice_ids"][0]), cooked);
    assert_eq!(
        refused(set(&place.owner, place.steak, full(0)).await),
        "version_conflict"
    );

    for (settings, code) in [
        (
            DishSettings {
                group: Some(Uuid::now_v7()),
                ..full(1)
            },
            "menu_group_not_found",
        ),
        (
            DishSettings {
                choices: vec![Uuid::now_v7()],
                ..full(1)
            },
            "choice_not_found",
        ),
        (
            DishSettings {
                choices: vec![cooked, cooked],
                ..full(1)
            },
            "choice_repeated",
        ),
        (
            DishSettings {
                choices: (0..6).map(|_| Uuid::now_v7()).collect(),
                ..full(1)
            },
            "too_many_choices",
        ),
        (
            DishSettings {
                position: Some(0),
                ..full(1)
            },
            "position_invalid",
        ),
    ] {
        assert_eq!(
            refused(set(&place.owner, place.steak, settings).await),
            code
        );
    }
    assert_eq!(
        refused(set(&place.owner, Uuid::now_v7(), full(0)).await),
        "product_not_found"
    );
    assert_eq!(
        refused(set(&place.waiter, place.steak, full(1)).await),
        "not_permitted"
    );

    let seen = menu(&place).await;
    assert_eq!(seen["dishes"], serde_json::json!([dish]));
    assert_eq!(uuid(&seen["choices"][0], "choice_id"), cooked);
    // A retired group's dishes are in none.
    succeeded(db::retire_menu_group(&pool().await, &place.owner, key(), "req", group, 1).await);
    assert!(menu(&place).await["dishes"][0]["group_id"].is_null());
}

fn uuid_of(value: &Value) -> Uuid {
    value.as_str().unwrap().parse().unwrap()
}

#[tokio::test]
async fn v33_a_question_gains_and_loses_answers_but_never_its_last() {
    let place = place(2_020).await;
    let pool = pool().await;
    assert_eq!(
        refused(new_choice(&place.owner, "Twice?", &[("Yes", 0), ("YES", 0)]).await),
        "option_name_taken"
    );
    let (cooked, medium, thick) = how_cooked(&place).await;
    assert_eq!(
        refused(new_choice(&place.owner, "how COOKED?", &[("Rare", 0)]).await),
        "choice_name_taken"
    );
    let more = async |text: &str| {
        db::add_choice_option(
            &pool,
            &place.owner,
            key(),
            "req",
            cooked,
            &NewOption::new(text, 0).unwrap(),
        )
        .await
    };
    assert_eq!(refused(more("medium").await), "option_name_taken");
    let grown = succeeded(more("Rare").await);
    assert_eq!(grown["options"].as_array().unwrap().len(), 3);
    for n in 4..=20 {
        succeeded(more(&format!("Way {n}")).await);
    }
    assert_eq!(refused(more("One more").await), "too_many_options");

    let drop = async |option, version| {
        db::retire_choice_option(&pool, &place.owner, key(), "req", cooked, option, version).await
    };
    assert_eq!(refused(drop(medium, 2).await), "version_conflict");
    succeeded(drop(medium, 1).await);
    assert_eq!(refused(drop(medium, 2).await), "option_retired");
    assert_eq!(refused(drop(Uuid::now_v7(), 1).await), "option_not_found");

    let one = succeeded(new_choice(&place.owner, "Ice?", &[("Yes", 0)]).await);
    let ice = uuid(&one, "choice_id");
    assert_eq!(
        refused(
            db::retire_choice_option(
                &pool,
                &place.owner,
                key(),
                "req",
                ice,
                uuid(&one["options"][0], "option_id"),
                1
            )
            .await
        ),
        "last_option"
    );
    assert_eq!(
        refused(db::retire_choice_option(&pool, &place.owner, key(), "req", ice, thick, 1).await),
        "option_not_found",
        "another question's"
    );
    // A dish stops asking a retired question.
    asks(&place, 0, &[ice, cooked]).await;
    succeeded(db::retire_choice(&pool, &place.owner, key(), "req", ice, 1).await);
    assert_eq!(
        refused(db::retire_choice(&pool, &place.owner, key(), "req", ice, 2).await),
        "choice_retired"
    );
    let seen = menu(&place).await;
    assert_eq!(seen["dishes"][0]["choice_ids"].as_array().unwrap().len(), 1);
    assert_eq!(seen["choices"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn v33_a_dish_off_today_is_not_ordered_in_that_branch_until_it_is_back_or_the_day_ends() {
    let place = place(2_030).await;
    let pool = pool().await;
    let order = open(&place).await;
    succeeded(add(&place, order, &[]).await);
    let off = async || {
        db::take_dish_off_today(
            &pool,
            &place.manager_at_till,
            key(),
            "req",
            place.steak,
            None,
        )
        .await
    };
    let back = async || {
        db::put_dish_back(
            &pool,
            &place.manager_at_till,
            key(),
            "req",
            place.steak,
            None,
        )
        .await
    };
    assert_eq!(refused(back().await), "dish_not_off");
    assert_eq!(succeeded(off().await)["off_today"], true);
    assert_eq!(refused(off().await), "dish_already_off");
    assert_eq!(uuid_of(&menu(&place).await["off_today"][0]), place.steak);
    assert_eq!(refused(add(&place, order, &[]).await), "dish_off_today");
    // What was ordered before stays, and can change.
    succeeded(db::set_order_line_quantity(&pool, &place.waiter, key(), "req", order, 1, 3).await);
    assert_eq!(succeeded(back().await)["off_today"], false);
    succeeded(add(&place, order, &[]).await);

    // Yesterday's absence is over.
    succeeded(off().await);
    sqlx::query(
        "UPDATE retail.restaurant_menu_absences \
         SET day = day - 1, taken_off_at = taken_off_at - interval '1 day' \
         WHERE organization_id = $1 AND ended_at IS NULL",
    )
    .bind(place.org.as_uuid())
    .execute(&mut superuser().await)
    .await
    .unwrap();
    assert!(
        menu(&place).await["off_today"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    succeeded(add(&place, order, &[]).await);

    assert_eq!(
        refused(
            db::take_dish_off_today(
                &pool,
                &place.owner,
                key(),
                "req",
                place.steak,
                Some(Uuid::now_v7())
            )
            .await
        ),
        "branch_not_found"
    );
    assert_eq!(
        refused(
            db::take_dish_off_today(&pool, &place.waiter, key(), "req", place.steak, None).await
        ),
        "not_permitted"
    );
}

#[tokio::test]
async fn v33_a_line_answers_every_question_once_and_the_answers_are_priced() {
    let place = place(2_040).await;
    let (cooked, medium, thick) = how_cooked(&place).await;
    let side = succeeded(new_choice(&place.owner, "Which side?", &[("Chips", 0)]).await);
    let chips = uuid(&side["options"][0], "option_id");
    let order = open(&place).await;
    assert_eq!(
        refused(add(&place, order, &[medium]).await),
        "option_not_found"
    );
    asks(&place, 0, &[cooked, uuid(&side, "choice_id")]).await;

    assert_eq!(refused(add(&place, order, &[]).await), "choice_required");
    assert_eq!(
        refused(add(&place, order, &[thick]).await),
        "choice_required"
    );
    assert_eq!(
        refused(add(&place, order, &[medium, thick, chips]).await),
        "answer_repeated"
    );
    assert_eq!(
        refused(add(&place, order, &[thick, Uuid::now_v7()]).await),
        "option_not_found"
    );
    // In any order; shown in the menu's.
    let added = succeeded(add(&place, order, &[chips, thick]).await);
    let line = &added["lines"][0];
    assert_eq!(line["unit_price_minor"], 12_000);
    assert_eq!(line["base_price_minor"], 10_000);
    assert_eq!(line["choices"][0]["name"], "How cooked?");
    assert_eq!(line["choices"][0]["option_name"], "Extra thick");
    assert_eq!(line["choices"][0]["price_change_minor"], 2_000);
    assert_eq!(line["choices"][1]["option_name"], "Chips");
    assert_eq!(added["total_minor"], 24_000);
}

#[tokio::test]
async fn v33_answers_stay_with_the_line_until_changed_and_go_to_the_kitchen_and_the_bill() {
    let place = place(2_050).await;
    let pool = pool().await;
    let (cooked, medium, thick) = how_cooked(&place).await;
    asks(&place, 0, &[cooked]).await;
    let order = open(&place).await;
    succeeded(add(&place, order, &[medium]).await);
    let ticket = succeeded(db::send_order(&pool, &place.waiter, key(), "req", order).await);
    assert_eq!(ticket["lines"][0]["station"], "kitchen");
    assert_eq!(ticket["lines"][0]["choices"][0]["option_name"], "Medium");
    assert!(ticket["lines"][0]["previous_choices"].is_null());

    let answer = async |options: &[Uuid]| {
        db::set_order_line_choices(&pool, &place.waiter, key(), "req", order, 1, options).await
    };
    assert_eq!(refused(answer(&[]).await), "choice_required");
    succeeded(answer(&[thick]).await);
    let ticket = succeeded(db::send_order(&pool, &place.waiter, key(), "req", order).await);
    assert_eq!(ticket["lines"][0]["change"], "changed");
    assert_eq!(
        ticket["lines"][0]["choices"][0]["option_name"],
        "Extra thick"
    );
    assert_eq!(
        ticket["lines"][0]["previous_choices"][0]["option_name"],
        "Medium"
    );
    assert_eq!(
        refused(db::send_order(&pool, &place.waiter, key(), "req", order).await),
        "nothing_to_send"
    );

    // The menu moves on; the line doesn't.
    succeeded(db::retire_choice_option(&pool, &place.owner, key(), "req", cooked, thick, 1).await);
    asks(&place, 1, &[]).await;
    succeeded(db::set_order_line_quantity(&pool, &place.waiter, key(), "req", order, 1, 3).await);
    let kept = succeeded(
        db::set_order_line_modifiers(&pool, &place.waiter, key(), "req", order, 1, &[]).await,
    );
    assert_eq!(kept["lines"][0]["choices"][0]["option_name"], "Extra thick");
    assert_eq!(kept["total_minor"], 36_000);

    let bill = succeeded(db::produce_bill(&pool, &place.waiter, key(), "req", order).await);
    assert_eq!(bill["total_minor"], 36_000);
    assert_eq!(bill["lines"][0]["unit_price_minor"], 12_000);
    assert_eq!(bill["lines"][0]["choices"][0]["option_name"], "Extra thick");
}

#[tokio::test]
async fn v33_a_unit_with_its_answers_costs_at_most_k1_000_000() {
    let place = place(2_060).await;
    let (cooked, _, thick) = how_cooked(&place).await;
    let dear = product(place.org, "Wagyu", 99_999_000).await;
    succeeded(
        set(
            &place.owner,
            dear,
            DishSettings {
                choices: vec![cooked],
                ..settings(0)
            },
        )
        .await,
    );
    let order = open(&place).await;
    assert_eq!(
        refused(
            db::add_order_line_with_choices(
                &pool().await,
                &place.waiter,
                key(),
                "req",
                order,
                dear,
                1,
                &[],
                &[thick]
            )
            .await
        ),
        "unit_price_too_high"
    );
}

/// A question put on a dish while waiters add that dish: each line is either
/// taken before it or refused `choice_required`, never a failure.
#[tokio::test]
async fn v33_a_question_added_while_dishes_are_ordered_is_a_refusal_not_a_failure() {
    let place = place(2_070).await;
    let (cooked, ..) = how_cooked(&place).await;
    let order = open(&place).await;
    let questions = [cooked];
    let (_, adds) = tokio::join!(asks(&place, 0, &questions), async {
        let mut codes = vec![];
        for _ in 0..15 {
            match add(&place, order, &[]).await {
                Ok(done) => codes.push(match done.outcome {
                    scanpay_tx::Outcome::Succeeded(_) => "added".to_owned(),
                    scanpay_tx::Outcome::Refused(code) => code,
                }),
                Err(error) => panic!("{error:?}"),
            }
        }
        codes
    });
    assert!(
        adds.iter().all(|c| c == "added" || c == "choice_required"),
        "{adds:?}"
    );
    assert_eq!(refused(add(&place, order, &[]).await), "choice_required");
}

#[tokio::test]
async fn v33_a_shop_has_no_menu_commands() {
    let place = place(2_080).await;
    testing::seed_product(&options().await, place.org, Product::Retail).await;
    assert_eq!(
        refused(new_group(&place.owner, "Grill").await),
        "product_not_enabled"
    );
    assert_eq!(
        refused(set(&place.owner, place.steak, settings(0)).await),
        "product_not_enabled"
    );
    assert_eq!(
        refused(new_choice(&place.owner, "Ice?", &[("Yes", 0)]).await),
        "product_not_enabled"
    );
    assert!(matches!(
        db::read_menu(&pool().await, ProductReader::Member(&place.owner), None).await,
        Err(CommandError::Refused("product_not_enabled"))
    ));
}
