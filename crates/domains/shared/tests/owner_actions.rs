//! ScanPay staff actions on Owners (slice S; decided by Mwapsam 27 Dec 2026)
//! against real PostgreSQL with the real roles: `manage_owners` staff ask,
//! with an identity check done, and a second one approves. Suspending and
//! removing are organization's to carry out (tested there and in the
//! worker); moving a sole Owner's number is done here.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL`. Uses `scanpay_shared_owner_actions_test`.

use scanpay_shared::{
    db,
    domain::{owner_action::OwnerActionRequest, registration::EndReason},
};
use scanpay_tx::{
    CommandError, Completed, Outcome, SignedIn, authenticate, authenticate_cashier,
    testing::{self, SeededUser},
};
use scanpay_types::{IdempotencyKey, OrganizationId, PhoneE164};
use serde_json::Value;
use sqlx::{Connection, PgConnection, PgPool, postgres::PgConnectOptions};
use tokio::sync::OnceCell;
use uuid::Uuid;

static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

async fn options() -> PgConnectOptions {
    PREPARED
        .get_or_init(|| testing::database("scanpay_shared_owner_actions_test"))
        .await
        .clone()
}

async fn superuser() -> PgConnection {
    PgConnection::connect_with(&options().await).await.unwrap()
}

async fn pool() -> PgPool {
    testing::app_pool(&options().await, 2).await
}

fn key() -> IdempotencyKey {
    Uuid::now_v7().to_string().parse().unwrap()
}

fn phone(n: u32) -> PhoneE164 {
    PhoneE164::parse(&testing::seeded_phone(n)).unwrap()
}

async fn staff(n: u32) -> SignedIn {
    let seeded = testing::seed_user(&options().await, n).await;
    testing::seed_staff_grant(&options().await, seeded.user_id, "manage_owners").await;
    authenticate(&pool().await, &seeded.token)
        .await
        .unwrap()
        .unwrap()
}

fn succeeded(result: Result<Completed, CommandError>) -> Value {
    match result {
        Ok(Completed {
            outcome: Outcome::Succeeded(value),
            ..
        }) => value,
        other => panic!("expected a success, got {other:?}"),
    }
}

fn refused(result: Result<Completed, CommandError>) -> String {
    match result {
        Err(CommandError::Refused(code)) => code.to_owned(),
        Ok(Completed {
            outcome: Outcome::Refused(code),
            ..
        }) => code,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

fn action_id(value: &Value) -> Uuid {
    value["owner_action_id"].as_str().unwrap().parse().unwrap()
}

fn why() -> EndReason {
    EndReason::parse("asked by the other Owner").unwrap()
}

fn asks(owner: Uuid, kind: &str, new_phone: Option<PhoneE164>) -> OwnerActionRequest {
    OwnerActionRequest::new(owner, kind, new_phone, "document_in_person", &why()).unwrap()
}

/// An organization with `count` active Owners, users `n` onwards, and two
/// staff members who may act on them.
struct Shop {
    org: OrganizationId,
    owners: Vec<SeededUser>,
    one: SignedIn,
    two: SignedIn,
}

async fn shop(n: u32, count: u32) -> Shop {
    let options = options().await;
    let first = testing::seed_user(&options, n).await;
    let org = testing::seed_organization(&options, first.user_id, "active").await;
    let mut owners = vec![first];
    for offset in 1..count {
        let owner = testing::seed_user(&options, n + offset).await;
        testing::seed_member(&options, org, owner.user_id, "owner", "active").await;
        owners.push(owner);
    }
    Shop {
        org,
        owners,
        one: staff(n + 5).await,
        two: staff(n + 6).await,
    }
}

async fn ask(
    shop: &Shop,
    by: &SignedIn,
    request: &OwnerActionRequest,
) -> Result<Completed, CommandError> {
    let org = shop.org.as_uuid();
    db::request_owner_action(&pool().await, by, key(), "req", org, request).await
}

async fn approve(by: &SignedIn, action: Uuid) -> Result<Completed, CommandError> {
    db::approve_owner_action(&pool().await, by, key(), "req", action).await
}

async fn status(by: &SignedIn, action: Uuid) -> String {
    let actions = db::owner_actions(&pool().await, by).await.unwrap();
    let found = actions.into_iter().find(|a| a.owner_action_id == action);
    found.unwrap().status
}

async fn number_of(user: Uuid) -> Vec<String> {
    sqlx::query_scalar("SELECT value_e164 FROM shared.user_identifiers WHERE user_id = $1")
        .bind(user)
        .fetch_all(&mut superuser().await)
        .await
        .unwrap()
}

#[tokio::test]
async fn slice_s_staff_see_the_owners_and_the_numbers_to_call_back() {
    let shop = shop(10, 2).await;
    let pool = pool().await;
    let org = shop.org.as_uuid();
    let seen = db::organization_owners(&pool, &shop.one, org).await;
    let seen = seen.unwrap();
    assert_eq!(seen.legal_name, "Test Organization Ltd");
    let phones: Vec<_> = seen
        .owners
        .iter()
        .filter_map(|o| o.phone_e164.clone())
        .collect();
    assert_eq!(phones.len(), 2);
    assert!(phones.contains(&phone(10).as_str().to_owned()));

    let other = testing::seed_user(&options().await, 18).await;
    testing::seed_staff_grant(&options().await, other.user_id, "register_business").await;
    for who in [&other, &shop.owners[0]] {
        let who = authenticate(&pool, &who.token).await.unwrap().unwrap();
        let refusal = |r: Result<(), CommandError>| {
            assert!(matches!(r, Err(CommandError::Refused("not_permitted"))));
        };
        refusal(db::organization_owners(&pool, &who, org).await.map(drop));
        refusal(db::owner_actions(&pool, &who).await.map(drop));
        let request = asks(shop.owners[0].user_id, "suspend", None);
        assert_eq!(refused(ask(&shop, &who, &request).await), "not_permitted");
    }
    let unknown = db::organization_owners(&pool, &shop.one, Uuid::now_v7()).await;
    assert!(matches!(
        unknown,
        Err(CommandError::Refused("organization_not_found"))
    ));
}

#[tokio::test]
async fn slice_s_nobody_approves_their_own_request() {
    let shop = shop(20, 2).await;
    let request = asks(shop.owners[1].user_id, "suspend", None);
    let action = action_id(&succeeded(ask(&shop, &shop.one, &request).await));
    assert_eq!(refused(approve(&shop.one, action).await), "self_approval");
    let pool = pool().await;
    let own = db::reject_owner_action(&pool, &shop.one, key(), "req", action, &why()).await;
    assert_eq!(refused(own), "self_approval");
    let theirs = db::withdraw_owner_action(&pool, &shop.two, key(), "req", action).await;
    assert_eq!(refused(theirs), "not_permitted");
    assert_eq!(status(&shop.two, action).await, "pending");

    let same = key();
    let approve_once =
        async || db::approve_owner_action(&pool, &shop.two, same, "req", action).await;
    let approved = succeeded(approve_once().await);
    assert_eq!(approved["status"], "approved");
    assert_eq!(succeeded(approve_once().await), approved, "a retry replays");
    let again = approve(&shop.two, action).await;
    assert_eq!(refused(again), "owner_action_not_pending");
    let events: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM shared.outbox_events \
         WHERE aggregate_id = $1 AND event_type = 'owner_action.approved'",
    )
    .bind(action)
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(events, 1);
}

#[tokio::test]
async fn slice_s_staff_who_own_the_business_take_no_part() {
    let shop = shop(30, 2).await;
    let owner = &shop.owners[0];
    testing::seed_staff_grant(&options().await, owner.user_id, "manage_owners").await;
    let pool = pool().await;
    let as_staff = authenticate(&pool, &owner.token).await.unwrap().unwrap();
    let request = asks(owner.user_id, "remove", None);
    assert_eq!(
        refused(ask(&shop, &as_staff, &request).await),
        "own_account"
    );
    let action = action_id(&succeeded(ask(&shop, &shop.one, &request).await));
    assert_eq!(refused(approve(&as_staff, action).await), "self_approval");
}

#[tokio::test]
async fn slice_s_suspending_or_removing_needs_exactly_two_active_owners() {
    for (n, count) in [(40, 1), (50, 3)] {
        let shop = shop(n, count).await;
        for kind in ["suspend", "remove"] {
            let request = asks(shop.owners[0].user_id, kind, None);
            let answer = ask(&shop, &shop.one, &request).await;
            assert_eq!(refused(answer), "not_two_owners", "{count} {kind}");
        }
    }
    let shop = shop(60, 2).await;
    let manager = testing::seed_user(&options().await, 69).await;
    testing::seed_member(
        &options().await,
        shop.org,
        manager.user_id,
        "manager",
        "active",
    )
    .await;
    let request = asks(manager.user_id, "remove", None);
    assert_eq!(
        refused(ask(&shop, &shop.one, &request).await),
        "owner_not_found"
    );

    // One at a time, and the second approval checks the Owners again.
    let request = asks(shop.owners[0].user_id, "remove", None);
    let action = action_id(&succeeded(ask(&shop, &shop.one, &request).await));
    let other = asks(shop.owners[1].user_id, "remove", None);
    assert_eq!(
        refused(ask(&shop, &shop.two, &other).await),
        "owner_action_open"
    );
    let (owner, options) = (shop.owners[1].user_id, options().await);
    testing::set_member_status(&options, shop.org, owner, "suspended").await;
    assert_eq!(refused(approve(&shop.two, action).await), "not_two_owners");
    assert_eq!(status(&shop.one, action).await, "pending");
    let pool = pool().await;
    let withdrawn = db::withdraw_owner_action(&pool, &shop.one, key(), "req", action).await;
    assert_eq!(succeeded(withdrawn)["status"], "withdrawn");
}

#[tokio::test]
async fn slice_s_a_second_staff_member_turns_a_request_down() {
    let shop = shop(70, 2).await;
    let request = asks(shop.owners[0].user_id, "suspend", None);
    let action = action_id(&succeeded(ask(&shop, &shop.one, &request).await));
    let pool = pool().await;
    let rejected = db::reject_owner_action(&pool, &shop.two, key(), "req", action, &why()).await;
    assert_eq!(succeeded(rejected)["status"], "rejected");
    assert_eq!(status(&shop.one, action).await, "rejected");
    // Another may then be asked for.
    succeeded(ask(&shop, &shop.two, &request).await);
}

#[tokio::test]
async fn slice_s_a_sole_owner_moves_to_a_new_number_and_the_old_one_ends() {
    let shop = shop(80, 1).await;
    let options = options().await;
    let owner = &shop.owners[0];
    let pool = pool().await;
    let till = testing::seed_till(&options, shop.org).await;
    let device = testing::seed_device(&options, shop.org, till, Uuid::now_v7().as_bytes()).await;
    let at_till = testing::seed_cashier_session(&options, owner, shop.org, device).await;
    let on_phone = testing::seed_bound_session(&options, owner, shop.org).await;
    sqlx::query(
        "INSERT INTO shared.member_pins (user_id, pin_hash, set_at, failed_attempts, version) \
         VALUES ($1, '$argon2id$x', clock_timestamp(), 0, 1)",
    )
    .bind(owner.user_id)
    .execute(&mut superuser().await)
    .await
    .unwrap();

    let request = asks(owner.user_id, "move_number", Some(phone(89)));
    let action = action_id(&succeeded(ask(&shop, &shop.one, &request).await));
    assert_eq!(refused(approve(&shop.one, action).await), "self_approval");
    assert!(
        authenticate(&pool, &owner.token).await.unwrap().is_some(),
        "nothing changes before the second person approves"
    );
    let moved = succeeded(approve(&shop.two, action).await);
    assert_eq!(moved["status"], "applied");
    assert!(!moved.to_string().contains("+260"), "no number: {moved}");

    assert_eq!(number_of(owner.user_id).await, [phone(89).as_str()]);
    for token in [&owner.token, &on_phone] {
        assert!(authenticate(&pool, token).await.unwrap().is_none());
    }
    let at_till = authenticate_cashier(&pool, &at_till.token).await;
    assert!(at_till.unwrap().is_none(), "the till session ended");
    let left: (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM shared.user_credentials \
                 WHERE user_id = $1 AND revoked_at IS NULL), \
                (SELECT count(*) FROM shared.member_pins WHERE user_id = $1)",
    )
    .bind(owner.user_id)
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(left, (0, 0), "device keys and PIN");
    let owners = db::organization_owners(&pool, &shop.one, shop.org.as_uuid()).await;
    let owners = owners.unwrap().owners;
    assert_eq!(owners.len(), 1, "still the Owner");
    assert_eq!(owners[0].user_id, owner.user_id);
    let numbers = db::moved_numbers(&pool, &shop.two, action).await.unwrap();
    assert_eq!(numbers, Some((phone(80), phone(89))));
}

#[tokio::test]
async fn slice_s_a_number_moves_only_for_a_sole_owner_and_to_a_free_number() {
    let two = shop(90, 2).await;
    let request = asks(two.owners[0].user_id, "move_number", Some(phone(99)));
    assert_eq!(
        refused(ask(&two, &two.one, &request).await),
        "not_sole_owner"
    );

    let shop = shop(100, 1).await;
    let owner = shop.owners[0].user_id;
    for taken in [100, 105] {
        let request = asks(owner, "move_number", Some(phone(taken)));
        assert_eq!(
            refused(ask(&shop, &shop.one, &request).await),
            "phone_in_use"
        );
    }
    // Taken by someone else before the approval: nothing moves.
    let request = asks(owner, "move_number", Some(phone(109)));
    let action = action_id(&succeeded(ask(&shop, &shop.one, &request).await));
    testing::seed_user(&options().await, 109).await;
    assert_eq!(refused(approve(&shop.two, action).await), "phone_in_use");
    assert_eq!(number_of(owner).await, [phone(100).as_str()]);
    assert_eq!(status(&shop.one, action).await, "pending");
}

#[tokio::test]
async fn slice_s_staff_who_belong_to_the_business_neither_ask_nor_decide() {
    let shop = shop(110, 2).await;
    let (options, pool) = (options().await, pool().await);
    let request = asks(shop.owners[0].user_id, "suspend", None);
    let action = action_id(&succeeded(ask(&shop, &shop.one, &request).await));
    for (n, role, status) in [
        (112, "manager", "active"),
        (113, "finance", "active"),
        (114, "cashier", "suspended"),
        (118, "viewer", "active"),
    ] {
        let member = staff(n).await;
        testing::seed_member(&options, shop.org, member.user_id(), role, status).await;
        let asked = ask(&shop, &member, &request).await;
        assert_eq!(refused(asked), "own_business", "{role}");
        let same = key();
        for _ in 0..2 {
            let answer = db::approve_owner_action(&pool, &member, same, "req", action).await;
            assert_eq!(refused(answer), "own_business", "{role}, and a retry");
        }
        let turned_down =
            db::reject_owner_action(&pool, &member, key(), "req", action, &why()).await;
        assert_eq!(refused(turned_down), "own_business", "{role}");
    }
    // The other Owner, who is on ScanPay's staff too.
    let other = &shop.owners[1];
    testing::seed_staff_grant(&options, other.user_id, "manage_owners").await;
    let other = authenticate(&pool, &other.token).await.unwrap().unwrap();
    assert_eq!(refused(ask(&shop, &other, &request).await), "own_business");
    assert_eq!(refused(approve(&other, action).await), "own_business");
    assert_eq!(status(&shop.one, action).await, "pending");

    // Belonging to another business, or having left this one, bars nobody.
    let elsewhere = testing::seed_user(&options, 117).await;
    let elsewhere = testing::seed_organization(&options, elsewhere.user_id, "active").await;
    let two = shop.two.user_id();
    testing::seed_member(&options, elsewhere, two, "manager", "active").await;
    testing::seed_member(&options, shop.org, two, "cashier", "departed").await;
    assert_eq!(
        succeeded(approve(&shop.two, action).await)["status"],
        "approved"
    );

    // Who asked may still take it back after joining the business.
    let other = self::shop(130, 2).await;
    let request = asks(other.owners[0].user_id, "suspend", None);
    let action = action_id(&succeeded(ask(&other, &other.one, &request).await));
    testing::seed_member(&options, other.org, other.one.user_id(), "viewer", "active").await;
    let withdrawn = db::withdraw_owner_action(&pool, &other.one, key(), "req", action).await;
    assert_eq!(succeeded(withdrawn)["status"], "withdrawn");
}

#[tokio::test]
async fn slice_s_the_other_owners_of_a_moved_persons_businesses_are_told() {
    let shop = shop(120, 1).await;
    let (options, pool) = (options().await, pool().await);
    let person = shop.owners[0].user_id;
    // The person is a Manager of one other business and an Owner of a second;
    // user 121 owns both, and is one person to tell.
    let co_owner = testing::seed_user(&options, 121).await.user_id;
    for role in ["manager", "owner"] {
        let org = testing::seed_organization(&options, co_owner, "active").await;
        testing::seed_member(&options, org, person, role, "active").await;
        if role == "owner" {
            for (n, role, status) in [
                (122, "owner", "active"),
                (123, "owner", "suspended"),
                (124, "manager", "active"),
            ] {
                let member = testing::seed_user(&options, n).await.user_id;
                testing::seed_member(&options, org, member, role, status).await;
            }
        }
    }
    // A business the person left tells nobody.
    let past = testing::seed_user(&options, 127).await.user_id;
    let past = testing::seed_organization(&options, past, "active").await;
    testing::seed_member(&options, past, person, "manager", "departed").await;

    let request = asks(person, "move_number", Some(phone(129)));
    let action = action_id(&succeeded(ask(&shop, &shop.one, &request).await));
    let told = async |by: &SignedIn| {
        let mut told = db::co_owner_phones(&pool, by, action).await.unwrap();
        told.sort_by(|a, b| a.as_str().cmp(b.as_str()));
        told
    };
    assert!(told(&shop.two).await.is_empty(), "not before the move");
    succeeded(approve(&shop.two, action).await);
    assert_eq!(told(&shop.two).await, [phone(121), phone(122)]);
    assert!(told(&shop.one).await.is_empty(), "only who approved it");
}
