//! POS-18 and V5 (Mwapsam, 27 Dec 2026): the Restaurant bills export,
//! `data.export`, one row per paid bill in the order they were paid, read a
//! page at a time and audited before its first row: its receipt number, order,
//! call number, table, split part, total, cash and recorded parts, tax, who
//! took the payment (the till session's opener) and branch. Refused outside
//! Restaurant. Against real PostgreSQL with the real roles.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL`. Uses
//! `scanpay_retail_restaurant_bill_export_test`.

use std::collections::BTreeMap;

use scanpay_retail::{
    db::{self, RunningExport},
    domain::{
        export::Export,
        report::ReportPeriod,
        restaurant::TableName,
        restaurant_bill::BillSplit,
        restaurant_bill_share::ShareRequest,
        sale::{RecordedMethod, TenderIntent, TenderKind},
        tax::TaxRate,
    },
};
use scanpay_tx::{Cashier, CommandError, SignedIn, testing};
use scanpay_types::{OrganizationId, Product};
use uuid::Uuid;

mod common;
use common::{
    at_till, k, key, member, options, pool, product, shop, signed_in, succeeded, superuser, user,
    uuid,
};

struct Cafe {
    org: OrganizationId,
    owner: SignedIn,
    host: Cashier,
    host_user: Uuid,
    waiter: Cashier,
    waiter_user: Uuid,
    till_session: Uuid,
    soda: Uuid,
    bread: Uuid,
}

async fn cafe(n: u32) -> Cafe {
    let pool = pool().await;
    let options = options().await;
    let owner_user = user(n).await;
    let org = testing::seed_organization(&options, owner_user.user_id, "active").await;
    testing::seed_product(&options, org, Product::Restaurant).await;
    let till = testing::seed_till(&options, org).await;
    let host_user = member(org, n + 1, "cashier").await;
    let host = at_till(&pool, &host_user, org, till).await;
    let waiter_user = member(org, n + 2, "cashier").await;
    let waiter = at_till(&pool, &waiter_user, org, till).await;
    let opened =
        succeeded(db::open_till_session(&pool, &host, key(), "req", till, k(10_000)).await);
    Cafe {
        org,
        owner: signed_in(&pool, &owner_user, org).await,
        host,
        host_user: host_user.user_id,
        waiter,
        waiter_user: waiter_user.user_id,
        till_session: uuid(&opened, "till_session_id"),
        soda: product(org, "Soda", 1_500).await,
        bread: product(org, "Bread", 2_500).await,
    }
}

/// An open order with two sodas and a bread (K55), at `table` or none.
async fn new_order(cafe: &Cafe, table: Option<Uuid>) -> Uuid {
    let pool = pool().await;
    let order = Uuid::now_v7();
    succeeded(db::open_order(&pool, &cafe.waiter, "req", order, table).await);
    succeeded(db::add_order_line(&pool, &cafe.waiter, key(), "req", order, cafe.soda, 2).await);
    succeeded(db::add_order_line(&pool, &cafe.waiter, key(), "req", order, cafe.bread, 1).await);
    order
}

async fn pay(cafe: &Cafe, bill: Uuid, payable: i64) {
    let cash = TenderIntent {
        payable: k(payable),
        amount: None,
        kind: TenderKind::Cash {
            received: k(payable),
            change: k(0),
        },
    };
    succeeded(db::tender_bill(&pool().await, &cafe.host, key(), "req", bill, cash, false).await);
}

async fn today() -> ReportPeriod {
    let day: String =
        sqlx::query_scalar("SELECT (clock_timestamp() AT TIME ZONE 'Africa/Lusaka')::date::text")
            .fetch_one(&mut superuser().await)
            .await
            .unwrap();
    ReportPeriod::parse(&day, &day).unwrap()
}

async fn export(who: &SignedIn, rows: u16) -> Result<String, CommandError> {
    let period = today().await;
    let mut running = RunningExport::start(
        &pool().await,
        who,
        "req-export",
        Export::RestaurantBills(period),
        None,
        rows,
    )
    .await?;
    let mut text = String::new();
    while let Some(page) = running.next_page().await? {
        text += &page;
    }
    Ok(text)
}

/// Its records as (column, value) lookups; no test value holds a comma.
fn records(csv: &str) -> Vec<BTreeMap<String, String>> {
    let mut lines = csv.split_terminator("\r\n");
    let header: Vec<&str> = lines.next().unwrap().split(',').collect();
    lines
        .map(|line| {
            let values: Vec<&str> = line.split(',').collect();
            assert_eq!(values.len(), header.len(), "{line}");
            header
                .iter()
                .zip(values)
                .map(|(h, v)| (h.to_string(), v.to_owned()))
                .collect()
        })
        .collect()
}

#[tokio::test]
async fn pos18_the_bills_export_has_each_paid_bill_and_no_others() {
    let cafe = cafe(1000).await;
    let table = succeeded(
        db::create_restaurant_table(
            &pool().await,
            &cafe.owner,
            key(),
            "req",
            &TableName::parse("T1").unwrap(),
            None,
        )
        .await,
    );
    let table = uuid(&table, "table_id");

    // A whole bill at T1, paid.
    let order = new_order(&cafe, Some(table)).await;
    let whole = succeeded(db::produce_bill(&pool().await, &cafe.waiter, key(), "req", order).await);
    let whole = uuid(&whole, "bill_id");
    pay(&cafe, whole, 5_500).await;
    // An equal split in two, both parts paid.
    let split_order = new_order(&cafe, None).await;
    let split = succeeded(
        db::produce_split_bill(
            &pool().await,
            &cafe.waiter,
            key(),
            "req",
            split_order,
            BillSplit::Equal(2),
        )
        .await,
    );
    let parts: Vec<Uuid> = split["bills"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| uuid(b, "bill_id"))
        .collect();
    for part in &parts {
        pay(&cafe, *part, 2_750).await;
    }
    // A bill nobody has paid.
    let unpaid = new_order(&cafe, None).await;
    succeeded(db::produce_bill(&pool().await, &cafe.waiter, key(), "req", unpaid).await);

    // Two rows a page: every paid bill once, in the order they were paid.
    let csv = export(&cafe.owner, 2).await.unwrap();
    let rows = records(&csv);
    let ids: Vec<&str> = rows.iter().map(|r| r["bill_id"].as_str()).collect();
    assert_eq!(
        ids,
        [whole, parts[0], parts[1]]
            .iter()
            .map(Uuid::to_string)
            .collect::<Vec<_>>(),
        "{csv}"
    );
    let first = &rows[0];
    for (column, value) in [
        ("order_id", order.to_string()),
        ("call_number", "1".into()),
        ("table_id", table.to_string()),
        ("table_name", "T1".into()),
        ("split_kind", String::new()),
        ("part_no", String::new()),
        ("part_count", String::new()),
        ("total_minor", "5500".into()),
        ("currency", "ZMW".into()),
        ("cash_minor", "5500".into()),
        ("recorded_external_minor", "0".into()),
        ("tax_rate_percent", String::new()),
        ("tax_minor", String::new()),
        ("paid_by_user_id", cafe.host_user.to_string()),
        ("produced_by_user_id", cafe.waiter_user.to_string()),
        ("till_session_id", cafe.till_session.to_string()),
    ] {
        assert_eq!(first[column], value, "{column}");
    }
    assert!(!first["receipt_number"].is_empty());
    assert!(!first["paid_at"].is_empty());
    assert!(!first["branch_id"].is_empty());
    for (row, part_no) in rows[1..].iter().zip(["1", "2"]) {
        assert_eq!(row["split_kind"], "equal");
        assert_eq!(row["part_no"], part_no);
        assert_eq!(row["part_count"], "2");
        assert_eq!(row["total_minor"], "2750");
        assert_eq!(row["table_id"], "");
    }

    // Audited before its first row, as every export is.
    let audited: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM shared.audit_records \
         WHERE organization_id = $1 AND action = 'export_restaurant_bills'",
    )
    .bind(cafe.org.as_uuid())
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(audited, 1);
}

#[tokio::test]
async fn v32_the_bills_export_lists_every_receipt_of_a_bill_paid_by_shares() {
    let cafe = cafe(1200).await;
    let pool = pool().await;
    let rate = TaxRate::parse_percent("16").unwrap();
    succeeded(db::create_tax_rate(&pool, &cafe.owner, key(), "req", rate, None).await);
    let order = new_order(&cafe, None).await;
    let bill = succeeded(db::produce_bill(&pool, &cafe.waiter, key(), "req", order).await);
    let bill = uuid(&bill, "bill_id");
    let mut listed = vec![];
    for what in [ShareRequest::Equal(2), ShareRequest::All] {
        let made = db::make_bill_share(&pool, &cafe.waiter, key(), "req", bill, what, true).await;
        let share = uuid(&succeeded(made)["share"], "share_id");
        let card = TenderIntent {
            payable: k(2_750),
            amount: None,
            kind: TenderKind::Recorded {
                method: RecordedMethod::Card,
                reference: None,
            },
        };
        let paid =
            db::pay_bill_share(&pool, &cafe.host, key(), "req", bill, share, card, true).await;
        let paid = succeeded(paid);
        listed.push(format!(
            "{}:2750:{}",
            paid["share"]["receipt_number"].as_str().unwrap(),
            paid["share"]["tax_minor"]
        ));
    }
    let whole = new_order(&cafe, None).await;
    let whole = succeeded(db::produce_bill(&pool, &cafe.waiter, key(), "req", whole).await);
    pay(&cafe, uuid(&whole, "bill_id"), 5_500).await;

    let rows = records(&export(&cafe.owner, 50).await.unwrap());
    assert_eq!(rows.len(), 2, "still one row a bill, so totals add up");
    assert_eq!(rows[0]["share_receipts"], listed.join("; "));
    assert!(listed[1].starts_with(&rows[0]["receipt_number"]));
    assert_eq!(rows[0]["total_minor"], "5500");
    assert_eq!(rows[1]["share_receipts"], "");
}

#[tokio::test]
async fn v5_the_bills_export_is_refused_outside_restaurant() {
    let retail = shop(1100).await;
    let refused = export(&retail.owner, 50).await;
    assert!(
        matches!(refused, Err(CommandError::Refused("product_not_enabled"))),
        "{refused:?}"
    );
}
