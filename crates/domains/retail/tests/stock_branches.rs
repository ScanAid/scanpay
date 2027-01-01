//! Stock per branch (POS-13; U6 as amended 27 Dec 2026; decided by Mwapsam
//! 1 Jan 2027: each branch must be accountable on its own). Each branch
//! counts a product by itself; a sale takes stock from its till's branch and
//! a return puts it back there; a till works only on its own branch, and a
//! member names one once there is more than one. Against real PostgreSQL with
//! the real roles.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL`. Uses `scanpay_retail_stock_branches_test`.

use scanpay_retail::{
    db::{self, LevelCursor, ProductReader, StockFilter},
    domain::{
        product::ProductFilter,
        refund::ReturnLine,
        stock::{RecordedKind, RecordedMovement},
    },
};
use scanpay_tx::{Cashier, CommandError, Completed, SignedIn, testing};
use uuid::Uuid;

mod common;
use common::*;

/// A shop with two branches, each with a till session open.
struct TwoBranches {
    shop: Shop,
    first: Uuid,
    second: Uuid,
    there: Shop2,
}

async fn two_branches(n: u32) -> TwoBranches {
    let shop = shop(n).await;
    let (first, second, there) = second_branch(&shop, n + 9).await;
    TwoBranches {
        shop,
        first,
        second,
        there,
    }
}

async fn count(
    who: &SignedIn,
    product: Uuid,
    branch: Option<Uuid>,
    units: i64,
) -> Result<Completed, CommandError> {
    db::start_stock_tracking(&pool().await, who, key(), "req", (product, branch), units).await
}

fn received(quantity: i64) -> RecordedMovement {
    RecordedMovement::parse(RecordedKind::Received, quantity, None).unwrap()
}

/// What `reader` sees of the product: (branch, tracked, on hand).
async fn levels(reader: ProductReader<'_>, filter: StockFilter) -> Vec<(Uuid, bool, Option<i64>)> {
    let page = db::list_stock_levels(&pool().await, reader, &filter, None, 100).await;
    let levels = page.unwrap().levels;
    levels
        .iter()
        .map(|l| (l.branch_id, l.tracked, l.on_hand))
        .collect()
}

fn of_branch(branch: Option<Uuid>) -> StockFilter {
    StockFilter::parse(branch, None).unwrap()
}

async fn on_product(reader: ProductReader<'_>, product: Uuid) -> Option<i64> {
    let filter = ProductFilter::default();
    let page = db::list_products(&pool().await, reader, None, 100, &filter).await;
    let products = page.unwrap().products;
    let found = products.into_iter().find(|p| p.product_id == product);
    found.unwrap().stock_on_hand
}

#[tokio::test]
async fn u6_each_branch_counts_its_own_stock_and_sells_from_it() {
    let b = two_branches(10).await;
    let (owner, soda) = (&b.shop.owner, b.shop.soda);
    let started = succeeded(count(owner, soda, Some(b.first), 10).await);
    assert_eq!(started["stock_on_hand"], 10);
    // The second branch hasn't counted: selling there moves nothing.
    sell_there(&b.shop, &b.there, soda, 1_500).await;
    succeeded(count(owner, soda, Some(b.second), 4).await);
    sell_there(&b.shop, &b.there, soda, 1_500).await;
    let all = levels(ProductReader::Member(owner), of_branch(None)).await;
    let mut expected = vec![(b.first, true, Some(10)), (b.second, true, Some(3))];
    expected.sort();
    assert_eq!(all, expected);

    let pool = pool().await;
    let ten = received(10);
    let took = db::record_stock_movement(&pool, owner, key(), "req", (soda, Some(b.second)), &ten);
    let took = succeeded(took.await);
    assert_eq!(uuid(&took, "branch_id"), b.second);
    assert_eq!(took["on_hand"], 13);
    let history = db::list_stock_movements(&pool, owner, (soda, Some(b.first)), None, 100).await;
    assert_eq!(history.unwrap().movements.len(), 1, "only its own history");
    succeeded(db::stop_stock_tracking(&pool, owner, key(), "req", (soda, Some(b.first))).await);
    let there = levels(ProductReader::Member(owner), of_branch(Some(b.second))).await;
    assert_eq!(there, [(b.second, true, Some(13))], "the other carries on");
}

/// Mwapsam, 1 Jan 2027: customers take goods back to the store they came
/// from, and the stock goes back to the branch that sold them.
#[tokio::test]
async fn u6_returned_goods_go_back_to_the_branch_that_sold_them() {
    let b = two_branches(30).await;
    let (owner, soda) = (&b.shop.owner, b.shop.soda);
    for branch in [b.first, b.second] {
        succeeded(count(owner, soda, Some(branch), 5).await);
    }
    let sale = sell_there(&b.shop, &b.there, soda, 1_500).await;
    let line = ReturnLine {
        line_no: 1,
        quantity: 1,
        restock: true,
    };
    let pool = pool().await;
    let back = db::record_return(&pool, owner, key(), "req", sale, &[line], "unopened").await;
    succeeded(back);
    for branch in [b.first, b.second] {
        let level = levels(ProductReader::Member(owner), of_branch(Some(branch))).await;
        assert_eq!(level, [(branch, true, Some(5))]);
    }
    // Stock stopped there since: nothing goes back, here or anywhere.
    let sale = sell_there(&b.shop, &b.there, soda, 1_500).await;
    let stopped = db::stop_stock_tracking(&pool, owner, key(), "req", (soda, Some(b.second)));
    succeeded(stopped.await);
    let back = db::record_return(&pool, owner, key(), "req", sale, &[line], "unopened").await;
    assert_eq!(succeeded(back)["lines"][0]["restock"], false);
    let level = levels(ProductReader::Member(owner), of_branch(Some(b.first))).await;
    assert_eq!(level, [(b.first, true, Some(5))]);
}

#[tokio::test]
async fn u6_with_several_branches_a_member_says_which_one() {
    let b = two_branches(50).await;
    let (owner, soda) = (&b.shop.owner, b.shop.soda);
    let pool = pool().await;
    let one = received(1);
    for branch in [None, Some(Uuid::now_v7())] {
        let code = match branch {
            None => "branch_required",
            Some(_) => "branch_not_found",
        };
        let of = (soda, branch);
        assert_eq!(refused(count(owner, soda, branch, 1).await), code);
        let moved = db::record_stock_movement(&pool, owner, key(), "req", of, &one).await;
        assert_eq!(refused(moved), code);
        let stopped = db::stop_stock_tracking(&pool, owner, key(), "req", of).await;
        assert_eq!(refused(stopped), code);
        let history = db::list_stock_movements(&pool, owner, of, None, 10).await;
        assert!(matches!(history, Err(CommandError::Refused(c)) if c == code));
    }
    // Another organization's branch is no branch here.
    let other = two_branches(70).await;
    assert_eq!(
        refused(count(owner, soda, Some(other.first), 1).await),
        "branch_not_found"
    );
    let filter = of_branch(Some(other.first));
    let listed =
        db::list_stock_levels(&pool, ProductReader::Member(owner), &filter, None, 10).await;
    assert!(matches!(
        listed,
        Err(CommandError::Refused("branch_not_found"))
    ));
    // One branch closed since: the one left needs no name.
    sqlx::query(
        "UPDATE shared.branches SET status = 'closed', version = version + 1 WHERE id = $1",
    )
    .bind(b.second)
    .execute(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(
        refused(count(owner, soda, Some(b.second), 1).await),
        "branch_not_found"
    );
    succeeded(count(owner, soda, None, 6).await);
    assert_eq!(
        levels(ProductReader::Member(owner), of_branch(None)).await,
        [(b.first, true, Some(6))]
    );
}

#[tokio::test]
async fn u6_a_till_counts_and_sees_only_its_own_branch() {
    let b = two_branches(90).await;
    let (pool, soda) = (pool().await, b.shop.soda);
    let till = b.there.cashier.till_id();
    let manager: Cashier = at_till(&pool, &b.shop.manager, b.shop.org, till).await;
    let elsewhere =
        db::start_stock_tracking(&pool, &manager, key(), "req", (soda, Some(b.first)), 9).await;
    assert_eq!(refused(elsewhere), "branch_not_found");
    let counted = db::start_stock_tracking(&pool, &manager, key(), "req", soda, 7).await;
    assert_eq!(succeeded(counted)["stock_on_hand"], 7);
    succeeded(count(&b.shop.owner, soda, Some(b.first), 20).await);

    let (here, there) = (&b.shop.cashier, &b.there.cashier);
    for (who, branch, units) in [(here, b.first, 20), (there, b.second, 7)] {
        let reader = ProductReader::Terminal(who);
        assert_eq!(
            levels(reader, of_branch(None)).await,
            [(branch, true, Some(units))]
        );
        assert_eq!(on_product(reader, soda).await, Some(units));
    }
    let filter = of_branch(Some(b.first));
    let peek =
        db::list_stock_levels(&pool, ProductReader::Terminal(there), &filter, None, 10).await;
    assert!(matches!(
        peek,
        Err(CommandError::Refused("branch_not_found"))
    ));
    assert_eq!(
        on_product(ProductReader::Member(&b.shop.owner), soda).await,
        None,
        "with several branches, one number on a product means nothing"
    );
}

#[tokio::test]
async fn u6_levels_are_paged_and_read_by_what_changed() {
    let b = two_branches(110).await;
    let owner = &b.shop.owner;
    for product in [b.shop.soda, b.shop.bread] {
        for branch in [b.first, b.second] {
            succeeded(count(owner, product, Some(branch), 5).await);
        }
    }
    let pool = pool().await;
    let reader = ProductReader::Member(owner);
    let (mut seen, mut after) = (vec![], None::<LevelCursor>);
    loop {
        let page = db::list_stock_levels(&pool, reader, &of_branch(None), after, 3)
            .await
            .unwrap();
        seen.extend(page.levels.iter().map(|l| (l.product_id, l.branch_id)));
        let Some(next) = page.next_cursor else { break };
        after = Some(next.parse().unwrap());
    }
    let mut all = vec![];
    for product in [b.shop.soda, b.shop.bread] {
        all.extend([b.first, b.second].map(|branch| (product, branch)));
    }
    all.sort();
    assert_eq!(seen, all, "each level once");

    sqlx::query("UPDATE retail.stock_levels SET updated_at = updated_at - interval '1 hour' WHERE organization_id = $1")
        .bind(b.shop.org.as_uuid())
        .execute(&mut superuser().await)
        .await
        .unwrap();
    let page = db::list_stock_levels(&pool, reader, &of_branch(None), None, 10).await;
    let since = page.unwrap().as_of;
    sell_there(&b.shop, &b.there, b.shop.soda, 1_500).await;
    let stop = (b.shop.bread, Some(b.first));
    succeeded(db::stop_stock_tracking(&pool, owner, key(), "req", stop).await);
    let changed = || StockFilter::parse(None, Some(&since)).unwrap();
    let mut moved = levels(reader, changed()).await;
    moved.sort_by_key(|l| l.1);
    assert_eq!(
        moved,
        [(b.first, false, None), (b.second, true, Some(4))],
        "a sale, and tracking that stopped"
    );
    assert!(StockFilter::parse(None, Some("yesterday")).is_err());
}

/// A till moved to another branch has none of its levels: asking only for
/// changes would leave most of them out for good.
#[tokio::test]
async fn u6_a_till_moved_to_another_branch_reads_its_stock_in_full() {
    let b = two_branches(150).await;
    let (pool, owner) = (pool().await, &b.shop.owner);
    for branch in [b.first, b.second] {
        succeeded(count(owner, b.shop.soda, Some(branch), 5).await);
    }
    let till = ProductReader::Terminal(&b.shop.cashier);
    let read = async |reader, branch, since: Option<&str>| {
        let filter = StockFilter::parse(branch, since).unwrap();
        db::list_stock_levels(&pool, reader, &filter, None, 100).await
    };
    let here = read(till, None, None).await.unwrap().as_of;
    assert!(read(till, None, Some(&here)).await.is_ok());
    let session = b.shop.till_session;
    let closed =
        db::close_till_session(&pool, &b.shop.cashier, key(), "req", session, k(10_000)).await;
    assert_eq!(succeeded(closed)["state"], "closed");
    let id = b.shop.cashier.till_id();
    succeeded(db::move_till(&pool, owner, key(), "req", id, b.second).await);
    let moved = |result| matches!(result, Err(CommandError::Refused("full_read_needed")));
    assert!(moved(read(till, None, Some(&here)).await));
    let full = read(till, None, None).await.unwrap();
    assert_eq!(full.levels[0].branch_id, b.second);
    assert!(read(till, None, Some(&full.as_of)).await.is_ok());
    // A member who read one branch and now asks for another, or for all.
    let member = ProductReader::Member(owner);
    let one = read(member, Some(b.first), None).await.unwrap().as_of;
    for branch in [Some(b.second), None] {
        assert!(moved(read(member, branch, Some(&one)).await));
    }
    let all = read(member, None, None).await.unwrap().as_of;
    assert!(
        read(member, Some(b.second), Some(&all)).await.is_ok(),
        "all holds each"
    );
}

/// A count in another branch says nothing about what this one sold.
#[tokio::test]
async fn v17_only_a_count_in_its_own_branch_can_cover_an_offline_sale() {
    let shop = offline_shop(130).await;
    let (first, second, _) = second_branch(&shop, 139).await;
    succeeded(count(&shop.owner, shop.soda, Some(second), 50).await);
    let sale = two_sodas(&shop, HOUR_MS, 1).await;
    let synced = succeeded(sync(&shop, &sale).await);
    assert_eq!(synced["state"], "completed", "{synced}");
    succeeded(count(&shop.owner, shop.soda, Some(first), 50).await);
    let sale = two_sodas(&shop, HOUR_MS, 2).await;
    let held = succeeded(sync(&shop, &sale).await);
    assert_eq!(held["reasons"], serde_json::json!(["stock_count_unclear"]));
    let _ = testing::seed_till;
}
