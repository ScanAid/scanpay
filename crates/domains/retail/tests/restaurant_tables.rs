//! V5 (decided 26 Dec 2026): Restaurant tables. A table is a named place in a
//! branch, managed by Owner and Manager (`table.manage`), read by every
//! active member, and refused outright (`product_not_enabled`) in an
//! organization that doesn't run Restaurant. Against real PostgreSQL with the
//! real roles.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL`. Uses `scanpay_retail_restaurant_tables_test`.

use scanpay_retail::{db, domain::restaurant::TableName};
use scanpay_tx::{CommandError, SignedIn, testing};
use scanpay_types::{OrganizationId, Product};
use serde_json::Value;
use uuid::Uuid;

mod common;
use common::{key, member, options, pool, refused, signed_in, succeeded, superuser, user, uuid};

struct Cafe {
    org: OrganizationId,
    owner: SignedIn,
    manager: SignedIn,
    cashier: SignedIn,
}

async fn cafe_running(n: u32, product: Option<Product>) -> Cafe {
    let pool = pool().await;
    let options = options().await;
    let owner_user = user(n).await;
    let org = testing::seed_organization(&options, owner_user.user_id, "active").await;
    if let Some(product) = product {
        testing::seed_product(&options, org, product).await;
    }
    let manager = member(org, n + 1, "manager").await;
    let cashier = member(org, n + 2, "cashier").await;
    Cafe {
        org,
        owner: signed_in(&pool, &owner_user, org).await,
        manager: signed_in(&pool, &manager, org).await,
        cashier: signed_in(&pool, &cashier, org).await,
    }
}

async fn cafe(n: u32) -> Cafe {
    cafe_running(n, Some(Product::Restaurant)).await
}

fn name(text: &str) -> TableName {
    TableName::parse(text).unwrap()
}

async fn create(
    who: &SignedIn,
    text: &str,
    branch: Option<Uuid>,
) -> Result<scanpay_tx::Completed, CommandError> {
    db::create_restaurant_table(&pool().await, who, key(), "req", &name(text), branch).await
}

async fn rename(
    who: &SignedIn,
    table: Uuid,
    version: i32,
    text: &str,
) -> Result<scanpay_tx::Completed, CommandError> {
    db::rename_restaurant_table(
        &pool().await,
        who,
        key(),
        "req",
        table,
        version,
        &name(text),
    )
    .await
}

async fn close(
    who: &SignedIn,
    table: Uuid,
    version: i32,
) -> Result<scanpay_tx::Completed, CommandError> {
    db::close_restaurant_table(&pool().await, who, key(), "req", table, version).await
}

async fn list(who: &SignedIn, branch: Option<Uuid>, closed: bool) -> Vec<Value> {
    db::list_restaurant_tables(
        &pool().await,
        db::ProductReader::Member(who),
        branch,
        closed,
    )
    .await
    .unwrap()
}

async fn default_branch(org: OrganizationId) -> Uuid {
    sqlx::query_scalar("SELECT id FROM shared.branches WHERE organization_id = $1 AND is_default")
        .bind(org.as_uuid())
        .fetch_one(&mut superuser().await)
        .await
        .unwrap()
}

async fn another_branch(org: OrganizationId, code: &str, status: &str) -> Uuid {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO shared.branches \
         (id, organization_id, code, name, status, is_default, created_by_user_id, created_at, \
          version) \
         VALUES ($1, $2, $3, 'Other', $4, false, $2, clock_timestamp(), 1)",
    )
    .bind(id)
    .bind(org.as_uuid())
    .bind(code)
    .bind(status)
    .execute(&mut superuser().await)
    .await
    .unwrap();
    id
}

#[tokio::test]
async fn v5_the_owner_creates_a_table_in_the_default_branch() {
    let cafe = cafe(100).await;
    let made = succeeded(create(&cafe.owner, "  T1 ", None).await);
    assert_eq!(made["name"], "T1");
    assert_eq!(made["status"], "active");
    assert_eq!(made["version"], 1);
    assert_eq!(uuid(&made, "branch_id"), default_branch(cafe.org).await);
    assert!(made["table_id"].is_string());
}

#[tokio::test]
async fn v5_a_manager_creates_a_table_in_a_chosen_active_branch() {
    let cafe = cafe(110).await;
    let patio = another_branch(cafe.org, "B02", "active").await;
    let made = succeeded(create(&cafe.manager, "Patio 1", Some(patio)).await);
    assert_eq!(uuid(&made, "branch_id"), patio);
}

#[tokio::test]
async fn v5_an_unknown_or_closed_branch_is_refused_branch_not_found() {
    let cafe = cafe(120).await;
    let closed = another_branch(cafe.org, "B03", "closed").await;
    for branch in [Uuid::now_v7(), closed] {
        assert_eq!(
            refused(create(&cafe.owner, "T1", Some(branch)).await),
            "branch_not_found"
        );
    }
}

#[tokio::test]
async fn v5_only_the_owner_and_a_manager_manage_tables() {
    let cafe = cafe(130).await;
    let made = succeeded(create(&cafe.owner, "T1", None).await);
    let table = uuid(&made, "table_id");
    for result in [
        create(&cafe.cashier, "T2", None).await,
        rename(&cafe.cashier, table, 1, "T9").await,
        close(&cafe.cashier, table, 1).await,
    ] {
        assert!(
            matches!(result, Err(CommandError::Refused("not_permitted"))),
            "{result:?}"
        );
    }
    assert_eq!(list(&cafe.owner, None, true).await.len(), 1);
}

#[tokio::test]
async fn v5_a_name_is_taken_by_an_active_table_in_the_branch_ignoring_case() {
    let cafe = cafe(140).await;
    succeeded(create(&cafe.owner, "Patio 2", None).await);
    for text in ["Patio 2", "patio 2", " PATIO 2 "] {
        assert_eq!(
            refused(create(&cafe.manager, text, None).await),
            "table_name_taken",
            "{text:?}"
        );
    }
    // The same name in another branch is another table.
    let other = another_branch(cafe.org, "B02", "active").await;
    succeeded(create(&cafe.owner, "Patio 2", Some(other)).await);
}

#[tokio::test]
async fn v5_a_closed_tables_name_can_be_used_again() {
    let cafe = cafe(150).await;
    let made = succeeded(create(&cafe.owner, "T7", None).await);
    succeeded(close(&cafe.owner, uuid(&made, "table_id"), 1).await);
    let again = succeeded(create(&cafe.owner, "T7", None).await);
    assert_ne!(again["table_id"], made["table_id"]);
}

#[tokio::test]
async fn v5_a_retry_returns_the_same_table_and_a_different_body_conflicts() {
    let cafe = cafe(160).await;
    let pool = pool().await;
    let same = key();
    let first = db::create_restaurant_table(&pool, &cafe.owner, same, "req", &name("T1"), None)
        .await
        .unwrap();
    let again = db::create_restaurant_table(&pool, &cafe.owner, same, "req", &name("T1"), None)
        .await
        .unwrap();
    assert_eq!(first.outcome, again.outcome);
    assert!(again.replayed);
    let other =
        db::create_restaurant_table(&pool, &cafe.owner, same, "req", &name("T2"), None).await;
    assert!(
        matches!(other, Err(CommandError::IdempotencyConflict)),
        "{other:?}"
    );
    assert_eq!(list(&cafe.owner, None, true).await.len(), 1);
}

#[tokio::test]
async fn v5_renaming_needs_the_current_version_and_bumps_it() {
    let cafe = cafe(170).await;
    let made = succeeded(create(&cafe.owner, "T1", None).await);
    let table = uuid(&made, "table_id");
    let renamed = succeeded(rename(&cafe.manager, table, 1, "Window 1").await);
    assert_eq!(renamed["name"], "Window 1");
    assert_eq!(renamed["version"], 2);
    assert_eq!(
        refused(rename(&cafe.manager, table, 1, "Window 2").await),
        "version_conflict"
    );
    assert_eq!(
        refused(rename(&cafe.manager, Uuid::now_v7(), 1, "X").await),
        "table_not_found"
    );
    succeeded(create(&cafe.owner, "T2", None).await);
    assert_eq!(
        refused(rename(&cafe.manager, table, 2, "t2").await),
        "table_name_taken"
    );
    // Renaming to the same name with a new case is the same table's own name.
    let recased = succeeded(rename(&cafe.manager, table, 2, "WINDOW 1").await);
    assert_eq!(recased["version"], 3);
}

#[tokio::test]
async fn v5_closing_is_final_and_a_closed_table_cannot_change() {
    let cafe = cafe(180).await;
    let made = succeeded(create(&cafe.owner, "T1", None).await);
    let table = uuid(&made, "table_id");
    assert_eq!(
        refused(close(&cafe.owner, table, 9).await),
        "version_conflict"
    );
    let closed = succeeded(close(&cafe.owner, table, 1).await);
    assert_eq!(closed["status"], "closed");
    assert_eq!(closed["version"], 2);
    assert_eq!(refused(close(&cafe.owner, table, 2).await), "table_closed");
    assert_eq!(
        refused(rename(&cafe.owner, table, 2, "T2").await),
        "table_closed"
    );
    assert_eq!(
        refused(close(&cafe.owner, Uuid::now_v7(), 1).await),
        "table_not_found"
    );
}

#[tokio::test]
async fn v5_every_member_reads_tables_by_name_and_closed_ones_are_hidden_by_default() {
    let cafe = cafe(190).await;
    let other = another_branch(cafe.org, "B02", "active").await;
    succeeded(create(&cafe.owner, "B table", None).await);
    succeeded(create(&cafe.owner, "A table", None).await);
    succeeded(create(&cafe.owner, "Other 1", Some(other)).await);
    let gone = succeeded(create(&cafe.owner, "Gone", None).await);
    succeeded(close(&cafe.owner, uuid(&gone, "table_id"), 1).await);

    for who in [&cafe.owner, &cafe.manager, &cafe.cashier] {
        let names: Vec<String> = list(who, None, false)
            .await
            .iter()
            .map(|t| t["name"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(names, ["A table", "B table", "Other 1"]);
    }
    let here = list(&cafe.cashier, Some(default_branch(cafe.org).await), false).await;
    assert_eq!(here.len(), 2);
    let all = list(&cafe.cashier, None, true).await;
    assert_eq!(all.len(), 4);
    assert!(all.iter().any(|t| t["status"] == "closed"));
}

#[tokio::test]
async fn pos_26_an_organization_that_does_not_run_restaurant_is_refused() {
    for (n, product) in [
        (200, Some(Product::Retail)),
        (210, Some(Product::Fuel)),
        (220, None),
    ] {
        let cafe = cafe_running(n, product).await;
        assert_eq!(
            refused(create(&cafe.owner, "T1", None).await),
            "product_not_enabled"
        );
        assert_eq!(
            refused(rename(&cafe.owner, Uuid::now_v7(), 1, "T2").await),
            "product_not_enabled"
        );
        assert_eq!(
            refused(close(&cafe.owner, Uuid::now_v7(), 1).await),
            "product_not_enabled"
        );
        let read = db::list_restaurant_tables(
            &pool().await,
            db::ProductReader::Member(&cafe.owner),
            None,
            false,
        )
        .await;
        assert!(
            matches!(read, Err(CommandError::Refused("product_not_enabled"))),
            "{read:?}"
        );
    }
}

#[tokio::test]
async fn r8_another_organization_never_sees_or_changes_a_table() {
    let ours = cafe(230).await;
    let theirs = cafe(240).await;
    let made = succeeded(create(&ours.owner, "T1", None).await);
    let table = uuid(&made, "table_id");
    assert!(list(&theirs.owner, None, true).await.is_empty());
    assert_eq!(
        refused(rename(&theirs.owner, table, 1, "Stolen").await),
        "table_not_found"
    );
    assert_eq!(
        refused(close(&theirs.owner, table, 1).await),
        "table_not_found"
    );
    // Their own table may use the same name: names are per organization.
    succeeded(create(&theirs.owner, "T1", None).await);
}

/// The name check lowers names the way the unique index does (PostgreSQL's
/// `lower`), so a non-ASCII name already taken is refused, not a 500 from
/// the index (review, 26 Dec 2026: Rust's and PostgreSQL's lowering differ,
/// for example on a Greek final sigma).
#[tokio::test]
async fn v5_a_taken_non_ascii_name_is_refused_table_name_taken() {
    let cafe = cafe(250).await;
    let made = succeeded(create(&cafe.owner, "ΟΔΟΣ", None).await);
    assert_eq!(
        refused(create(&cafe.owner, "ΟΔΟΣ", None).await),
        "table_name_taken"
    );
    let other = succeeded(create(&cafe.owner, "Ä 1", None).await);
    assert_eq!(
        refused(rename(&cafe.manager, uuid(&other, "table_id"), 1, "ΟΔΟΣ").await),
        "table_name_taken"
    );
    assert_eq!(made["name"], "ΟΔΟΣ");
}
