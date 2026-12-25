//! Customer records (V24, decided by Mwapsam 24 Dec 2026) against real
//! PostgreSQL with the real roles: creating, editing, erasing, finding, who
//! may do which, and that no personal data is left in a stored command result
//! or an audit record.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL`. Uses `scanpay_commerce_customers_test`.
//! Each test seeds its own organization, so they run in parallel.

use scanpay_commerce::{
    db::{self, Customer},
    domain::customer::{CustomerChange, CustomerSearch, NewCustomer},
};
use scanpay_tx::{CommandError, Completed, SignedIn};
use scanpay_types::OrganizationId;
use uuid::Uuid;

mod common;
use common::*;

fn new(name: &str, phone: Option<&str>) -> NewCustomer {
    NewCustomer::parse(name, phone, None, true).unwrap()
}

async fn create(who: &SignedIn, customer: &NewCustomer) -> Result<Completed, CommandError> {
    db::create_customer(&pool().await, who, key(), "req-customer", customer).await
}

async fn created(who: &SignedIn, name: &str, phone: Option<&str>) -> Uuid {
    uuid(
        &succeeded(create(who, &new(name, phone)).await),
        "customer_id",
    )
}

async fn read(who: &SignedIn, id: Uuid) -> Option<Customer> {
    db::read_customer(&pool().await, who, id).await.unwrap()
}

async fn update(
    who: &SignedIn,
    id: Uuid,
    change: &CustomerChange,
) -> Result<Completed, CommandError> {
    db::update_customer(&pool().await, who, key(), "req-customer", id, change).await
}

async fn erase(who: &SignedIn, id: Uuid) -> Result<Completed, CommandError> {
    db::erase_customer(&pool().await, who, key(), "req-customer", id).await
}

async fn names(who: &SignedIn, search: &CustomerSearch) -> Vec<String> {
    db::list_customers(&pool().await, who, None, 100, search)
        .await
        .unwrap()
        .customers
        .into_iter()
        .map(|c| c.name)
        .collect()
}

fn nobody() -> CustomerSearch {
    CustomerSearch::parse(None, None).unwrap()
}

/// The organization's audit records for `action`, as (outcome, target id).
async fn audits(org: OrganizationId, action: &str) -> Vec<(String, Option<Uuid>)> {
    sqlx::query_as(
        "SELECT outcome, target_id FROM shared.audit_records \
         WHERE organization_id = $1 AND action = $2 ORDER BY occurred_at",
    )
    .bind(org.as_uuid())
    .bind(action)
    .fetch_all(&mut superuser().await)
    .await
    .unwrap()
}

#[tokio::test]
async fn v24_an_owner_creates_a_customer_and_a_retry_replays_it() {
    let shop = shop(100).await;
    let pool = pool().await;
    let customer = NewCustomer::parse(
        "Mulenga Banda",
        Some("0971110001"),
        Some("prefers SMS"),
        true,
    )
    .unwrap();
    let k = key();
    let first = db::create_customer(&pool, &shop.owner, k, "req", &customer)
        .await
        .unwrap();
    assert!(!first.replayed);
    let id = uuid(&succeeded(Ok(first)), "customer_id");

    let again = db::create_customer(&pool, &shop.owner, k, "req", &customer)
        .await
        .unwrap();
    assert!(again.replayed);
    assert_eq!(uuid(&succeeded(Ok(again)), "customer_id"), id);

    let other = new("Someone else", None);
    assert!(matches!(
        db::create_customer(&pool, &shop.owner, k, "req", &other).await,
        Err(CommandError::IdempotencyConflict)
    ));

    let customer = read(&shop.owner, id).await.unwrap();
    assert_eq!(customer.name, "Mulenga Banda");
    assert_eq!(customer.phone.as_deref(), Some("+260971110001"));
    assert_eq!(customer.note.as_deref(), Some("prefers SMS"));
    assert_eq!((customer.status.as_str(), customer.version), ("active", 1));
}

#[tokio::test]
async fn v24_a_stored_result_and_an_audit_record_hold_no_personal_data() {
    let shop = shop(110).await;
    let id = created(&shop.owner, "Zulu Findlay", Some("0971110011")).await;
    update(
        &shop.owner,
        id,
        &CustomerChange::parse(1, Some("Zulu Findlay Jr"), None, Some(Some("vip"))).unwrap(),
    )
    .await
    .unwrap();
    erase(&shop.owner, id).await.unwrap();

    let mut conn = superuser().await;
    let results: Vec<String> = sqlx::query_scalar(
        "SELECT result::text FROM commerce.command_keys WHERE organization_id = $1",
    )
    .bind(shop.org.as_uuid())
    .fetch_all(&mut conn)
    .await
    .unwrap();
    assert_eq!(results.len(), 3);
    for result in &results {
        assert!(
            !result.contains("Zulu") && !result.contains("971110011") && !result.contains("vip"),
            "{result}"
        );
    }
    let audit_text: Vec<String> =
        sqlx::query_scalar("SELECT a::text FROM shared.audit_records a WHERE organization_id = $1")
            .bind(shop.org.as_uuid())
            .fetch_all(&mut conn)
            .await
            .unwrap();
    assert!(!audit_text.is_empty());
    for record in &audit_text {
        assert!(
            !record.contains("Zulu") && !record.contains("971110011") && !record.contains("vip"),
            "{record}"
        );
    }
}

#[tokio::test]
async fn v24_a_phone_another_customer_holds_is_refused_and_the_refusal_is_stored() {
    let shop = shop(120).await;
    let other = shop_other().await;
    created(&shop.owner, "First", Some("0971110021")).await;

    let pool = pool().await;
    let second = new("Second", Some("0971110021"));
    let k = key();
    let result = db::create_customer(&pool, &shop.owner, k, "req", &second).await;
    assert_eq!(refused(result), "customer_phone_taken");
    let again = db::create_customer(&pool, &shop.owner, k, "req", &second)
        .await
        .unwrap();
    assert!(again.replayed, "the refusal is stored and replayed");

    created(&other.owner, "Another organization", Some("0971110021")).await;
    // Customers with no phone never collide.
    created(&shop.owner, "No phone", None).await;
    created(&shop.owner, "No phone", None).await;
}

async fn shop_other() -> Shop {
    shop(125).await
}

#[tokio::test]
async fn v24_an_edit_needs_the_current_version_and_moves_it() {
    let shop = shop(130).await;
    let id = created(&shop.owner, "Chanda", Some("0971110031")).await;
    let taken = created(&shop.owner, "Other", Some("0971110032")).await;

    let rename = CustomerChange::parse(1, Some("Chanda Mwila"), None, None).unwrap();
    let done = succeeded(update(&shop.manager, id, &rename).await);
    assert_eq!(uuid(&done, "customer_id"), id);
    let now = read(&shop.owner, id).await.unwrap();
    assert_eq!((now.name.as_str(), now.version), ("Chanda Mwila", 2));
    assert_eq!(
        now.phone.as_deref(),
        Some("+260971110031"),
        "left out: kept"
    );

    assert_eq!(
        refused(update(&shop.owner, id, &rename).await),
        "version_conflict",
        "the same stale version again"
    );

    let clear = CustomerChange::parse(2, None, Some(None), Some(Some("regular"))).unwrap();
    succeeded(update(&shop.owner, id, &clear).await);
    let now = read(&shop.owner, id).await.unwrap();
    assert_eq!(now.phone, None, "null clears the phone");
    assert_eq!(now.note.as_deref(), Some("regular"));
    assert_eq!(now.version, 3);

    let steal = CustomerChange::parse(3, None, Some(Some("0971110032")), None).unwrap();
    assert_eq!(
        refused(update(&shop.owner, id, &steal).await),
        "customer_phone_taken"
    );
    assert_eq!(read(&shop.owner, taken).await.unwrap().version, 1);

    let same = CustomerChange::parse(3, Some("Chanda Mwila"), None, None).unwrap();
    succeeded(update(&shop.owner, id, &same).await);
    assert_eq!(
        read(&shop.owner, id).await.unwrap().version,
        3,
        "a change that changes nothing keeps the version"
    );

    let unknown = update(&shop.owner, Uuid::now_v7(), &rename).await;
    assert_eq!(refused(unknown), "customer_not_found");
}

#[tokio::test]
async fn v24_erasing_blanks_the_record_keeps_the_row_and_frees_the_phone() {
    let shop = shop(140).await;
    let id = created(&shop.owner, "Mwansa Phiri", Some("0971110041")).await;
    let pool = pool().await;
    let k = key();
    let done = db::erase_customer(&pool, &shop.manager, k, "req", id)
        .await
        .unwrap();
    assert_eq!(uuid(&succeeded(Ok(done)), "customer_id"), id);
    assert!(
        db::erase_customer(&pool, &shop.manager, k, "req", id)
            .await
            .unwrap()
            .replayed
    );

    let gone = read(&shop.owner, id).await.unwrap();
    assert_eq!(gone.status, "erased");
    assert_eq!(gone.name, "Erased customer");
    assert_eq!((gone.phone, gone.note), (None, None));
    assert_eq!(gone.version, 2);

    assert_eq!(refused(erase(&shop.owner, id).await), "customer_erased");
    let rename = CustomerChange::parse(2, Some("Back"), None, None).unwrap();
    assert_eq!(
        refused(update(&shop.owner, id, &rename).await),
        "customer_erased"
    );
    assert_eq!(
        refused(erase(&shop.owner, Uuid::now_v7()).await),
        "customer_not_found"
    );

    created(&shop.owner, "New holder", Some("0971110041")).await;
    assert!(
        !names(&shop.owner, &nobody())
            .await
            .contains(&"Erased customer".to_owned()),
        "an erased customer is not listed"
    );
}

#[tokio::test]
async fn v24_who_may_manage_and_who_may_look_up() {
    let shop = shop(150).await;
    let id = created(&shop.owner, "Kasonde", Some("0971110051")).await;
    let change = CustomerChange::parse(1, Some("Kasonde B"), None, None).unwrap();

    for (role, who) in [
        ("finance", &shop.finance),
        ("cashier", &shop.cashier),
        ("viewer", &shop.viewer),
    ] {
        assert_eq!(
            refused(create(who, &new("x", None)).await),
            "not_permitted",
            "{role} create"
        );
        assert_eq!(
            refused(update(who, id, &change).await),
            "not_permitted",
            "{role} update"
        );
        assert_eq!(
            refused(erase(who, id).await),
            "not_permitted",
            "{role} erase"
        );
    }
    for (role, who) in [("cashier", &shop.cashier), ("viewer", &shop.viewer)] {
        assert!(read(who, id).await.is_some(), "{role} reads");
        assert_eq!(names(who, &nobody()).await, ["Kasonde"], "{role} lists");
    }
    let finance = db::read_customer(&pool().await, &shop.finance, id).await;
    assert!(matches!(
        finance,
        Err(CommandError::Refused("not_permitted"))
    ));
    let finance = db::list_customers(&pool().await, &shop.finance, None, 10, &nobody()).await;
    assert!(matches!(
        finance,
        Err(CommandError::Refused("not_permitted"))
    ));
    succeeded(create(&shop.manager, &new("By the manager", None)).await);

    let denied = audits(shop.org, "erase_customer").await;
    assert!(
        denied.iter().filter(|(o, _)| o == "refused").count() >= 3,
        "a refused erase is audited too (R9): {denied:?}"
    );
}

#[tokio::test]
async fn v24_find_by_a_name_part_or_a_phone_and_page_through() {
    let shop = shop(160).await;
    let other = shop_other_for(165).await;
    created(&shop.owner, "Mulenga Banda", Some("0971110061")).await;
    created(&shop.owner, "Chanda Mulenga", None).await;
    created(&shop.owner, "Bwalya", Some("0971110062")).await;
    created(&other.owner, "Mulenga Elsewhere", None).await;

    let by_name = CustomerSearch::parse(Some("MULEN"), None).unwrap();
    let mut found = names(&shop.owner, &by_name).await;
    found.sort();
    assert_eq!(found, ["Chanda Mulenga", "Mulenga Banda"]);
    let by_phone = CustomerSearch::parse(None, Some("0971110062")).unwrap();
    assert_eq!(names(&shop.owner, &by_phone).await, ["Bwalya"]);
    let both = CustomerSearch::parse(Some("mulen"), Some("0971110062")).unwrap();
    assert!(names(&shop.owner, &both).await.is_empty());
    let wild = CustomerSearch::parse(Some("%"), None).unwrap();
    assert!(
        names(&shop.owner, &wild).await.is_empty(),
        "a % in a search is a character, not a wildcard"
    );

    let pool = pool().await;
    let first = db::list_customers(&pool, &shop.owner, None, 2, &nobody())
        .await
        .unwrap();
    assert_eq!(first.customers.len(), 2);
    let cursor = first.next_cursor.expect("more follow");
    let second = db::list_customers(&pool, &shop.owner, Some(cursor), 2, &nobody())
        .await
        .unwrap();
    assert_eq!(second.customers.len(), 1);
    assert_eq!(second.next_cursor, None);
}

async fn shop_other_for(n: u32) -> Shop {
    shop(n).await
}

#[tokio::test]
async fn r08_another_organizations_customer_is_unknown_for_every_call() {
    let (mine, theirs) = (shop(170).await, shop(175).await);
    let id = created(&theirs.owner, "Not yours", Some("0971110071")).await;
    assert!(read(&mine.owner, id).await.is_none());
    let change = CustomerChange::parse(1, Some("Mine now"), None, None).unwrap();
    assert_eq!(
        refused(update(&mine.owner, id, &change).await),
        "customer_not_found"
    );
    assert_eq!(refused(erase(&mine.owner, id).await), "customer_not_found");
    assert_eq!(read(&theirs.owner, id).await.unwrap().name, "Not yours");
}

#[tokio::test]
async fn r09_each_change_is_audited_against_its_customer() {
    let shop = shop(180).await;
    let id = created(&shop.owner, "Audited", None).await;
    update(
        &shop.owner,
        id,
        &CustomerChange::parse(1, Some("Audited B"), None, None).unwrap(),
    )
    .await
    .unwrap();
    erase(&shop.owner, id).await.unwrap();
    for action in ["create_customer", "update_customer", "erase_customer"] {
        let records = audits(shop.org, action).await;
        assert_eq!(records.len(), 1, "{action}");
        assert_eq!(records[0].0, "succeeded", "{action}");
        assert_eq!(records[0].1, Some(id), "{action}");
    }
}
