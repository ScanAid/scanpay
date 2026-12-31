//! The product catalogue (04 §8.4; POS-10; V4a decided 18 Dec 2026) against
//! real PostgreSQL with the real roles: `create_product` and
//! `update_product` through the member runner, and the paged list for a
//! member or a till terminal.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL`. Uses `scanpay_retail_products_test`. Each
//! test seeds its own users and organization.

use scanpay_retail::{
    db::{self, ProductReader},
    domain::product::{NewProduct, ProductChange, ProductFilter},
};
use scanpay_tx::{
    Cashier, CommandError, Completed, Outcome, SignedIn, authenticate, authenticate_cashier,
    testing::{self, SeededUser},
};
use scanpay_types::{IdempotencyKey, OrganizationId};
use serde_json::Value;
use sqlx::{Connection, PgConnection, PgPool, postgres::PgConnectOptions};
use tokio::sync::OnceCell;
use uuid::Uuid;

static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

async fn options() -> PgConnectOptions {
    PREPARED
        .get_or_init(|| testing::database("scanpay_retail_products_test"))
        .await
        .clone()
}

async fn superuser() -> PgConnection {
    PgConnection::connect_with(&options().await).await.unwrap()
}

async fn pool() -> PgPool {
    testing::app_pool(&options().await, 2).await
}

async fn user(n: u32) -> SeededUser {
    testing::seed_user(&options().await, n).await
}

async fn organization(owner: &SeededUser) -> OrganizationId {
    testing::seed_organization(&options().await, owner.user_id, "active").await
}

/// `who`, signed in with a session bound to `org`.
async fn signed_in(pool: &PgPool, who: &SeededUser, org: OrganizationId) -> SignedIn {
    let token = testing::seed_bound_session(&options().await, who, org).await;
    authenticate(pool, &token).await.unwrap().unwrap()
}

async fn member(pool: &PgPool, org: OrganizationId, n: u32, role: &str) -> SignedIn {
    let seeded = user(n).await;
    testing::seed_member(&options().await, org, seeded.user_id, role, "active").await;
    signed_in(pool, &seeded, org).await
}

/// `who` signed in as cashier on a new terminal of a new till.
async fn at_till(pool: &PgPool, who: &SeededUser, org: OrganizationId, seed: u8) -> Cashier {
    let options = options().await;
    let till = testing::seed_till(&options, org).await;
    let device = testing::seed_device(&options, org, till, &[seed; 8]).await;
    let seeded = testing::seed_cashier_session(&options, who, org, device).await;
    authenticate_cashier(pool, &seeded.token)
        .await
        .unwrap()
        .unwrap()
}

fn key(n: u32) -> IdempotencyKey {
    format!("0193b3a0-0000-7000-8000-{n:012}").parse().unwrap()
}

fn product(name: &str, price: i64, sku: Option<&str>, barcode: Option<&str>) -> NewProduct {
    NewProduct::parse(name, price, "ZMW", sku, barcode).unwrap()
}

async fn create(
    pool: &PgPool,
    who: &SignedIn,
    n: u32,
    request: &NewProduct,
) -> Result<Completed, CommandError> {
    db::create_product(pool, who, key(n), "req-product", request).await
}

async fn update(
    pool: &PgPool,
    who: &SignedIn,
    n: u32,
    product_id: Uuid,
    change: &ProductChange,
) -> Result<Completed, CommandError> {
    db::update_product(pool, who, key(n), "req-product", product_id, change).await
}

fn succeeded(result: Result<Completed, CommandError>) -> Value {
    match result.map(|c| c.outcome) {
        Ok(Outcome::Succeeded(value)) => value,
        other => panic!("expected success, got {other:?}"),
    }
}

fn refused(result: Result<Completed, CommandError>) -> String {
    match result.map(|c| c.outcome) {
        Ok(Outcome::Refused(code)) => code,
        Err(CommandError::Refused(code)) => code.to_owned(),
        other => panic!("expected a refusal, got {other:?}"),
    }
}

fn id_of(value: &Value) -> Uuid {
    value["product_id"].as_str().unwrap().parse().unwrap()
}

fn price_to(version: i64, price: i64) -> ProductChange {
    ProductChange::parse(version, None, Some(price), None, None, None).unwrap()
}

#[tokio::test]
async fn pos10_an_owner_creates_a_product_and_a_retry_returns_it() {
    let pool = pool().await;
    let owner = user(1).await;
    let org = organization(&owner).await;
    let owner = signed_in(&pool, &owner, org).await;

    let request = product("Soda 500ml", 1_500, Some("soda-500"), Some("6001234567890"));
    let created = succeeded(create(&pool, &owner, 1, &request).await);
    assert_eq!(created["name"], "Soda 500ml");
    assert_eq!(created["unit_price_minor"], 1_500);
    assert_eq!(created["currency"], "ZMW");
    assert_eq!(created["sku"], "SODA-500");
    assert_eq!(created["barcode"], "6001234567890");
    assert_eq!(created["active"], true);
    assert_eq!(created["version"], 1);

    let replay = create(&pool, &owner, 1, &request).await.unwrap();
    assert!(replay.replayed);
    assert_eq!(replay.outcome, Outcome::Succeeded(created.clone()));

    let page = db::list_products(
        &pool,
        ProductReader::Member(&owner),
        None,
        100,
        &ProductFilter::default(),
    )
    .await
    .unwrap();
    assert_eq!(page.next_cursor, None);
    assert_eq!(
        serde_json::to_value(&page.products).unwrap(),
        Value::Array(vec![created.clone()])
    );

    let audited: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM shared.audit_records \
         WHERE organization_id = $1 AND action = 'create_product' AND target_id = $2",
    )
    .bind(org.as_uuid())
    .bind(id_of(&created))
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(audited, 1);
}

#[tokio::test]
async fn a_taken_sku_or_barcode_is_refused_and_the_refusal_is_stored() {
    let pool = pool().await;
    let owner = user(2).await;
    let org = organization(&owner).await;
    let owner = signed_in(&pool, &owner, org).await;
    succeeded(
        create(
            &pool,
            &owner,
            2,
            &product("Soda", 1_500, Some("S1"), Some("600")),
        )
        .await,
    );

    let same_sku = product("Other", 900, Some("s1"), None);
    assert_eq!(
        refused(create(&pool, &owner, 3, &same_sku).await),
        "sku_taken"
    );
    let replay = create(&pool, &owner, 3, &same_sku).await.unwrap();
    assert!(replay.replayed, "the refusal is stored");
    let same_barcode = product("Other", 900, None, Some("600"));
    assert_eq!(
        refused(create(&pool, &owner, 4, &same_barcode).await),
        "barcode_taken"
    );
    succeeded(create(&pool, &owner, 5, &product("Plain", 900, None, None)).await);
    succeeded(create(&pool, &owner, 6, &product("Plain", 900, None, None)).await);
}

#[tokio::test]
async fn an_update_changes_the_product_moves_its_version_and_keeps_the_price_change() {
    let pool = pool().await;
    let owner_user = user(3).await;
    let org = organization(&owner_user).await;
    let owner = signed_in(&pool, &owner_user, org).await;
    let created =
        succeeded(create(&pool, &owner, 7, &product("Soda", 1_500, Some("S"), None)).await);
    let id = id_of(&created);

    let change = ProductChange::parse(
        1,
        Some("Soda 330ml"),
        Some(1_200),
        Some(None),
        Some(Some("6009")),
        Some(false),
    )
    .unwrap();
    let updated = succeeded(update(&pool, &owner, 8, id, &change).await);
    assert_eq!(updated["name"], "Soda 330ml");
    assert_eq!(updated["unit_price_minor"], 1_200);
    assert_eq!(updated["sku"], Value::Null);
    assert_eq!(updated["barcode"], "6009");
    assert_eq!(updated["active"], false);
    assert_eq!(updated["version"], 2);
    assert!(
        update(&pool, &owner, 8, id, &change)
            .await
            .unwrap()
            .replayed
    );

    let (old, new, by): (i64, i64, Uuid) = sqlx::query_as(
        "SELECT old_price_minor, new_price_minor, changed_by_user_id \
         FROM retail.product_price_changes WHERE product_id = $1",
    )
    .bind(id)
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!((old, new, by), (1_500, 1_200, owner_user.user_id));

    let renamed = ProductChange::parse(2, Some("Soda can"), None, None, None, None).unwrap();
    succeeded(update(&pool, &owner, 9, id, &renamed).await);
    let changes: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM retail.product_price_changes WHERE product_id = $1",
    )
    .bind(id)
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(changes, 1, "a rename is not a price change");
    let audited: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM shared.audit_records \
         WHERE organization_id = $1 AND action = 'update_product' AND target_id = $2",
    )
    .bind(org.as_uuid())
    .bind(id)
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(audited, 2);
}

#[tokio::test]
async fn a_stale_version_is_refused_version_conflict_and_nothing_changes() {
    let pool = pool().await;
    let owner = user(4).await;
    let org = organization(&owner).await;
    let owner = signed_in(&pool, &owner, org).await;
    let id = id_of(&succeeded(
        create(&pool, &owner, 10, &product("Soda", 1_500, None, None)).await,
    ));
    succeeded(update(&pool, &owner, 11, id, &price_to(1, 1_400)).await);

    assert_eq!(
        refused(update(&pool, &owner, 12, id, &price_to(1, 1_300)).await),
        "version_conflict"
    );
    let page = db::list_products(
        &pool,
        ProductReader::Member(&owner),
        None,
        100,
        &ProductFilter::default(),
    )
    .await
    .unwrap();
    assert_eq!(
        (page.products[0].unit_price_minor, page.products[0].version),
        (1_400, 2)
    );
}

#[tokio::test]
async fn an_update_that_changes_nothing_keeps_the_version() {
    let pool = pool().await;
    let owner = user(5).await;
    let org = organization(&owner).await;
    let owner = signed_in(&pool, &owner, org).await;
    let id = id_of(&succeeded(
        create(&pool, &owner, 13, &product("Soda", 1_500, None, None)).await,
    ));

    let same = succeeded(update(&pool, &owner, 14, id, &price_to(1, 1_500)).await);
    assert_eq!(
        (same["unit_price_minor"].as_i64(), same["version"].as_i64()),
        (Some(1_500), Some(1))
    );
    let changes: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM retail.product_price_changes WHERE product_id = $1",
    )
    .bind(id)
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(changes, 0);
}

#[tokio::test]
async fn a_sku_or_barcode_held_by_another_product_even_inactive_is_refused_until_cleared() {
    let pool = pool().await;
    let owner = user(6).await;
    let org = organization(&owner).await;
    let owner = signed_in(&pool, &owner, org).await;
    let old = id_of(&succeeded(
        create(
            &pool,
            &owner,
            15,
            &product("Old", 1_500, Some("S"), Some("600")),
        )
        .await,
    ));
    let retire = ProductChange::parse(1, None, None, None, None, Some(false)).unwrap();
    succeeded(update(&pool, &owner, 16, old, &retire).await);
    let new = id_of(&succeeded(
        create(&pool, &owner, 17, &product("New", 1_500, None, None)).await,
    ));

    let take_sku = ProductChange::parse(1, None, None, Some(Some("s")), None, None).unwrap();
    assert_eq!(
        refused(update(&pool, &owner, 18, new, &take_sku).await),
        "sku_taken"
    );
    let take_barcode = ProductChange::parse(1, None, None, None, Some(Some("600")), None).unwrap();
    assert_eq!(
        refused(update(&pool, &owner, 19, new, &take_barcode).await),
        "barcode_taken"
    );

    let clear = ProductChange::parse(2, None, None, Some(None), Some(None), None).unwrap();
    succeeded(update(&pool, &owner, 20, old, &clear).await);
    let both =
        ProductChange::parse(1, None, None, Some(Some("S")), Some(Some("600")), None).unwrap();
    let moved = succeeded(update(&pool, &owner, 21, new, &both).await);
    assert_eq!(
        (moved["sku"].as_str(), moved["barcode"].as_str()),
        (Some("S"), Some("600"))
    );

    let keep = ProductChange::parse(2, None, None, Some(Some("S")), None, Some(true)).unwrap();
    succeeded(update(&pool, &owner, 22, new, &keep).await);
}

#[tokio::test]
async fn r08_another_organizations_product_is_not_found_and_never_listed() {
    let pool = pool().await;
    let (a, b) = (user(7).await, user(8).await);
    let (org_a, org_b) = (organization(&a).await, organization(&b).await);
    let (a, b) = (
        signed_in(&pool, &a, org_a).await,
        signed_in(&pool, &b, org_b).await,
    );
    let id = id_of(&succeeded(
        create(&pool, &a, 23, &product("Soda", 1_500, Some("S"), None)).await,
    ));

    assert_eq!(
        refused(update(&pool, &b, 24, id, &price_to(1, 1)).await),
        "product_not_found"
    );
    assert_eq!(
        refused(update(&pool, &b, 25, Uuid::now_v7(), &price_to(1, 1)).await),
        "product_not_found"
    );
    let page = db::list_products(
        &pool,
        ProductReader::Member(&b),
        None,
        100,
        &ProductFilter::default(),
    )
    .await
    .unwrap();
    assert!(page.products.is_empty());
    succeeded(create(&pool, &b, 26, &product("Soda", 1_500, Some("S"), None)).await);
}

#[tokio::test]
async fn dec31_a_cashier_reads_the_catalogue_but_never_writes_it() {
    let pool = pool().await;
    let owner = user(9).await;
    let org = organization(&owner).await;
    let owner = signed_in(&pool, &owner, org).await;
    let id = id_of(&succeeded(
        create(&pool, &owner, 27, &product("Soda", 1_500, None, None)).await,
    ));
    let cashier = member(&pool, org, 10, "cashier").await;

    assert_eq!(
        refused(create(&pool, &cashier, 28, &product("Gum", 500, None, None)).await),
        "not_permitted"
    );
    assert_eq!(
        refused(update(&pool, &cashier, 29, id, &price_to(1, 1)).await),
        "not_permitted"
    );
    let page = db::list_products(
        &pool,
        ProductReader::Member(&cashier),
        None,
        100,
        &ProductFilter::default(),
    )
    .await
    .unwrap();
    assert_eq!(page.products.len(), 1, "05 §2: all roles read products");
}

#[tokio::test]
async fn pos10_a_managers_change_at_a_till_is_audited_with_the_member_the_session_and_the_device() {
    let pool = pool().await;
    let (owner, manager) = (user(30).await, user(31).await);
    let org = organization(&owner).await;
    testing::seed_member(&options().await, org, manager.user_id, "manager", "active").await;
    let till = at_till(&pool, &manager, org, 30).await;

    let soda = product("Soda", 1_500, None, None);
    let made = db::create_product(&pool, &till, key(300), "req-product", &soda).await;
    let id = id_of(&succeeded(made));
    let change = price_to(1, 1_600);
    succeeded(db::update_product(&pool, &till, key(301), "req-product", id, &change).await);
    succeeded(db::start_stock_tracking(&pool, &till, key(302), "req-product", id, 24).await);

    type Audited = (String, Option<Uuid>, Option<Uuid>, Option<Uuid>);
    let audited: Vec<Audited> = sqlx::query_as(
        "SELECT action, actor_ref, session_ref, device_ref FROM shared.audit_records \
         WHERE organization_id = $1 AND target_id = $2 ORDER BY occurred_at",
    )
    .bind(org.as_uuid())
    .bind(id)
    .fetch_all(&mut superuser().await)
    .await
    .unwrap();
    let by = |action: &str| {
        (
            action.to_owned(),
            Some(manager.user_id),
            Some(till.cashier_session_id()),
            Some(till.device_id()),
        )
    };
    assert_eq!(
        audited,
        [
            by("create_product"),
            by("update_product"),
            by("start_stock_tracking")
        ]
    );
}

#[tokio::test]
async fn the_list_pages_by_id_and_can_leave_out_inactive_products() {
    let pool = pool().await;
    let owner = user(11).await;
    let org = organization(&owner).await;
    let owner = signed_in(&pool, &owner, org).await;
    let mut ids = Vec::new();
    for (n, name) in (30..).zip(["A", "B", "C"]) {
        ids.push(id_of(&succeeded(
            create(&pool, &owner, n, &product(name, 100, None, None)).await,
        )));
    }
    let retire = ProductChange::parse(1, None, None, None, None, Some(false)).unwrap();
    succeeded(update(&pool, &owner, 33, ids[1], &retire).await);
    let reader = ProductReader::Member(&owner);

    let first = db::list_products(&pool, reader, None, 2, &ProductFilter::default())
        .await
        .unwrap();
    assert_eq!(
        first
            .products
            .iter()
            .map(|p| p.product_id)
            .collect::<Vec<_>>(),
        ids[..2]
    );
    assert_eq!(first.next_cursor, Some(ids[1]));
    let second = db::list_products(
        &pool,
        reader,
        first.next_cursor,
        2,
        &ProductFilter::default(),
    )
    .await
    .unwrap();
    assert_eq!(
        second
            .products
            .iter()
            .map(|p| p.product_id)
            .collect::<Vec<_>>(),
        ids[2..]
    );
    assert_eq!(second.next_cursor, None);

    let sellable = db::list_products(&pool, reader, None, 100, &active())
        .await
        .unwrap();
    assert_eq!(
        sellable
            .products
            .iter()
            .map(|p| p.product_id)
            .collect::<Vec<_>>(),
        [ids[0], ids[2]]
    );
}

#[tokio::test]
async fn a_till_terminal_reads_its_organizations_catalogue() {
    let pool = pool().await;
    let (owner_user, other_user) = (user(12).await, user(13).await);
    let (org, other) = (
        organization(&owner_user).await,
        organization(&other_user).await,
    );
    let owner = signed_in(&pool, &owner_user, org).await;
    let other_owner = signed_in(&pool, &other_user, other).await;
    let id = id_of(&succeeded(
        create(&pool, &owner, 34, &product("Soda", 1_500, None, None)).await,
    ));
    succeeded(create(&pool, &other_owner, 35, &product("Gum", 500, None, None)).await);

    let terminal = at_till(&pool, &owner_user, org, 1).await;
    let page = db::list_products(
        &pool,
        ProductReader::Terminal(&terminal),
        None,
        100,
        &active(),
    )
    .await
    .unwrap();
    assert_eq!(
        page.products
            .iter()
            .map(|p| p.product_id)
            .collect::<Vec<_>>(),
        [id]
    );
}

#[tokio::test]
async fn pos13_a_barcode_finds_its_one_product() {
    let pool = pool().await;
    let (a, b) = (user(60).await, user(61).await);
    let (org_a, org_b) = (organization(&a).await, organization(&b).await);
    let (a, b) = (
        signed_in(&pool, &a, org_a).await,
        signed_in(&pool, &b, org_b).await,
    );
    let soda = succeeded(create(&pool, &a, 61, &product("Soda", 1_500, None, Some("6001"))).await);
    succeeded(create(&pool, &a, 62, &product("Bread", 2_500, None, Some("6002"))).await);
    succeeded(create(&pool, &a, 63, &product("Loose", 100, None, None)).await);
    let find = async |who, code| {
        db::list_products(
            &pool,
            ProductReader::Member(who),
            None,
            100,
            &ProductFilter::parse(false, Some(code), None, None).unwrap(),
        )
        .await
        .unwrap()
        .products
    };
    let found = find(&a, "6001").await;
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].product_id, id_of(&soda));
    assert!(find(&a, "600").await.is_empty(), "the whole code only");
    assert!(find(&b, "6001").await.is_empty(), "R8");
}

fn active() -> ProductFilter {
    ProductFilter::parse(true, None, None, None).unwrap()
}

#[tokio::test]
async fn pos10_a_search_is_part_of_a_name_or_sku_or_the_start_of_a_barcode() {
    let pool = pool().await;
    let owner = user(70).await;
    let org = organization(&owner).await;
    let owner = signed_in(&pool, &owner, org).await;
    for (n, name, sku, barcode) in [
        (400, "Washing powder 1 kg", Some("WP-1"), Some("6001")),
        (401, "White bread", None, Some("7600")),
        (402, "Sugar 100% cane", Some("SUG_1"), None),
    ] {
        succeeded(create(&pool, &owner, n, &product(name, 100, sku, barcode)).await);
    }
    let find = async |q| {
        let filter = ProductFilter::parse(false, None, Some(q), None).unwrap();
        db::list_products(&pool, ProductReader::Member(&owner), None, 100, &filter)
            .await
            .unwrap()
            .products
            .into_iter()
            .map(|p| p.name)
            .collect::<Vec<_>>()
    };
    let powder = ["Washing powder 1 kg"];
    assert_eq!(find("POWDER").await, powder, "any part, any case");
    assert_eq!(find("wp-").await, powder, "a SKU");
    assert_eq!(find("60").await, powder, "a barcode from its start only");
    assert_eq!(find("%").await, ["Sugar 100% cane"], "% is a character");
    assert_eq!(find("_").await, ["Sugar 100% cane"], "_ is a character");
    assert!(find("soap").await.is_empty());
    assert_eq!(find("w").await.len(), 2, "every match, in the list's order");
}

/// Everything in the organization last changed an hour ago.
async fn an_hour_ago(org: OrganizationId) {
    sqlx::query(
        "UPDATE retail.products SET updated_at = clock_timestamp() - interval '1 hour', \
         version = version + 1 WHERE organization_id = $1",
    )
    .bind(org.as_uuid())
    .execute(&mut superuser().await)
    .await
    .unwrap();
}

async fn changed(pool: &PgPool, owner: &SignedIn, since: &str) -> Vec<(String, bool)> {
    let filter = ProductFilter::parse(false, None, None, Some(since)).unwrap();
    db::list_products(pool, ProductReader::Member(owner), None, 100, &filter)
        .await
        .unwrap()
        .products
        .into_iter()
        .map(|p| (p.name, p.active))
        .collect()
}

async fn as_of(pool: &PgPool, owner: &SignedIn) -> String {
    let all = ProductFilter::default();
    db::list_products(pool, ProductReader::Member(owner), None, 100, &all)
        .await
        .unwrap()
        .as_of
}

#[tokio::test]
async fn pos10_what_changed_since_is_new_changed_or_stopped_products_and_never_stock() {
    let pool = pool().await;
    let owner = user(71).await;
    let org = organization(&owner).await;
    let owner = signed_in(&pool, &owner, org).await;
    let mut ids = Vec::new();
    for (n, name) in (410..).zip(["Same", "Dearer", "Stopped", "Counted"]) {
        ids.push(id_of(&succeeded(
            create(&pool, &owner, n, &product(name, 100, None, None)).await,
        )));
    }
    an_hour_ago(org).await;
    let since = as_of(&pool, &owner).await;
    assert!(changed(&pool, &owner, &since).await.is_empty());

    let dearer = ProductChange::parse(2, None, Some(200), None, None, None).unwrap();
    succeeded(update(&pool, &owner, 414, ids[1], &dearer).await);
    let stopped = ProductChange::parse(2, None, None, None, None, Some(false)).unwrap();
    succeeded(update(&pool, &owner, 415, ids[2], &stopped).await);
    succeeded(db::start_stock_tracking(&pool, &owner, key(416), "req-product", ids[3], 5).await);
    succeeded(create(&pool, &owner, 417, &product("New", 100, None, None)).await);
    assert_eq!(
        changed(&pool, &owner, &since).await,
        [
            ("Dearer".to_owned(), true),
            ("Stopped".to_owned(), false),
            ("New".to_owned(), true),
        ],
        "a stopped product too, so a till drops it; a count is not a change \
         (decided 27 Dec 2026: stock never moves a product's change cursor)"
    );
}

#[tokio::test]
async fn pos10_a_change_still_being_saved_during_a_read_is_in_the_next_one() {
    let pool = pool().await;
    let owner = user(72).await;
    let org = organization(&owner).await;
    let owner = signed_in(&pool, &owner, org).await;
    let id = id_of(&succeeded(
        create(&pool, &owner, 420, &product("Slow", 100, None, None)).await,
    ));
    an_hour_ago(org).await;

    let mut db = superuser().await;
    let mut saving = db.begin().await.unwrap();
    sqlx::query(
        "UPDATE retail.products SET unit_price_minor = 300, updated_at = clock_timestamp(), \
         version = version + 1 WHERE id = $1",
    )
    .bind(id)
    .execute(&mut *saving)
    .await
    .unwrap();
    // Times are whole seconds: be past the one the change was made in.
    tokio::time::sleep(std::time::Duration::from_millis(1_100)).await;
    let since = as_of(&pool, &owner).await;
    saving.commit().await.unwrap();

    assert_eq!(
        changed(&pool, &owner, &since).await,
        [("Slow".to_owned(), true)]
    );
}

/// The size planned for (decided 27 Dec 2026): about 5,000 products.
#[tokio::test]
async fn pos10_five_thousand_products_are_paged_searched_and_kept_current() {
    let pool = pool().await;
    let seeded = user(73).await;
    let org = organization(&seeded).await;
    let owner = signed_in(&pool, &seeded, org).await;
    sqlx::query(
        "INSERT INTO retail.products (id, organization_id, name, active, unit_price_minor, \
                currency, created_by_user_id, created_at, updated_at, version) \
         SELECT gen_random_uuid(), $1, 'Item ' || n, true, 100, 'ZMW', $2, t, t, 1 \
         FROM generate_series(1, 5000) n, (SELECT clock_timestamp() - interval '1 hour' AS t)",
    )
    .bind(org.as_uuid())
    .bind(seeded.user_id)
    .execute(&mut superuser().await)
    .await
    .unwrap();

    let (mut after, mut seen, mut pages) = (None, std::collections::HashSet::new(), 0);
    let mut since = None;
    loop {
        let all = ProductFilter::default();
        let page = db::list_products(&pool, ProductReader::Member(&owner), after, 500, &all)
            .await
            .unwrap();
        since.get_or_insert(page.as_of);
        seen.extend(page.products.into_iter().map(|p| p.product_id));
        pages += 1;
        after = page.next_cursor;
        if after.is_none() {
            break;
        }
    }
    assert_eq!((seen.len(), pages), (5_000, 10), "each once");

    succeeded(create(&pool, &owner, 430, &product("Soap", 100, None, None)).await);
    assert_eq!(
        changed(&pool, &owner, &since.unwrap()).await,
        [("Soap".to_owned(), true)],
        "one product, not five thousand"
    );
    let filter = ProductFilter::parse(false, None, Some("item 4999"), None).unwrap();
    let found = db::list_products(&pool, ProductReader::Member(&owner), None, 100, &filter)
        .await
        .unwrap()
        .products;
    assert_eq!(found.len(), 1);
}
