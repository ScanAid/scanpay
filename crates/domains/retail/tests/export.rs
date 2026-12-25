//! Data export (Phase 2; POS-18) against real PostgreSQL with the real
//! roles: what each export holds, on which Africa/Lusaka day, read a page at
//! a time; who may export (`data.export`), rechecked on every page; and the
//! audit record each export leaves before its first row.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL`. Uses `scanpay_retail_export_test`.

use common::*;
use scanpay_retail::{
    db::{self, RunningExport, SaleLineRequest},
    domain::{export::Export, report::ReportPeriod, tax::TaxRate},
};
use scanpay_tx::{CommandError, SignedIn, testing};
use uuid::Uuid;

mod common;

/// A whole export's CSV, read `rows` at a time.
async fn export(who: &SignedIn, export: Export, rows: u16) -> String {
    export_in(who, export, None, rows).await
}

/// The same, for one branch.
async fn export_in(who: &SignedIn, export: Export, branch: Option<Uuid>, rows: u16) -> String {
    let mut running = RunningExport::start(&pool().await, who, "req-export", export, branch, rows)
        .await
        .unwrap();
    let mut text = String::new();
    while let Some(page) = running.next_page().await.unwrap() {
        text += &page;
    }
    text
}

/// Its records as (column, value) lookups. No test value holds a comma, so
/// splitting is enough; every record must have the header's width.
fn records(csv: &str) -> Vec<std::collections::BTreeMap<String, String>> {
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

fn refused(result: Result<RunningExport, CommandError>) -> &'static str {
    match result {
        Err(CommandError::Refused(code)) => code,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

macro_rules! assert_record {
    ($record:expr, { $($column:literal: $value:expr),* $(,)? }) => {
        $(assert_eq!($record[$column], $value.to_string(), $column);)*
    };
}

#[tokio::test]
async fn pos18_the_sales_export_has_each_completed_sales_lines_and_no_others() {
    let shop = shop(10).await;
    let pool = pool().await;
    let first = sell(&shop, &[(shop.soda, 2), (shop.bread, 1)], 5_500).await;
    let second = sell(&shop, &[(shop.bread, 1)], 2_500).await;
    let line = [SaleLineRequest {
        product_id: shop.soda,
        quantity: 1,
    }];
    let (open, voided) = (Uuid::now_v7(), Uuid::now_v7());
    succeeded(db::create_sale(&pool, &shop.cashier, "req", open, &line).await);
    succeeded(db::create_sale(&pool, &shop.cashier, "req", voided, &line).await);
    succeeded(db::void_sale(&pool, &shop.cashier, key(), "req", voided, "left").await);

    let sales = Export::Sales(recent().await);
    let csv = export(&shop.owner, sales, 50).await;
    let rows = records(&csv);
    assert_eq!(rows.len(), 3, "{csv}");
    assert_record!(rows[0], {
        "sale_id": first, "line_no": 1, "product_id": shop.soda, "product_name": "Soda",
        "quantity": 2, "unit_price_minor": 1_500, "line_total_minor": 3_000,
        "currency": "ZMW", "tender_origin": "cash", "till_session_id": shop.till_session,
        "completed_by_user_id": shop.cashier_user.user_id,
    });
    assert_record!(rows[1], { "sale_id": first, "line_no": 2, "product_name": "Bread" });
    assert_record!(rows[2], { "sale_id": second, "line_no": 1, "line_total_minor": 2_500 });
    assert_eq!(rows[0]["receipt_number"], rows[1]["receipt_number"]);
    assert!(rows[0]["receipt_number"].contains(&rows[0]["till_code"]));
    assert!(
        rows[0]["completed_at"].ends_with("+02:00"),
        "Africa/Lusaka, as the period is: {}",
        rows[0]["completed_at"]
    );

    // A page can end inside a sale; nothing repeats or goes missing.
    for rows in [1, 2, 3] {
        assert_eq!(export(&shop.owner, sales, rows).await, csv, "{rows} a page");
    }
}

#[tokio::test]
async fn pos18_products_returns_refunds_and_till_sessions_export_their_records() {
    let shop = shop(20).await;
    let pool = pool().await;
    let sale = sell(&shop, &[(shop.soda, 2), (shop.bread, 1)], 5_500).await;
    let returned = give_back(&shop, sale, 1).await;
    refund(&shop, returned, 1_000).await;
    let asked = succeeded(
        db::request_cash_refund(&pool, &shop.cashier, key(), "req", returned, k(500)).await,
    );
    let period = recent().await;

    let open = export(&shop.owner, Export::TillSessions(period), 50).await;
    assert!(records(&open).is_empty(), "no cash-up yet: {open}");
    // Float K100 + K55 of sales − K10 refunded.
    succeeded(
        db::close_till_session(
            &pool,
            &shop.cashier,
            key(),
            "req",
            shop.till_session,
            k(14_500),
        )
        .await,
    );
    let sessions = records(&export(&shop.owner, Export::TillSessions(period), 50).await);
    assert_eq!(sessions.len(), 1);
    assert_record!(sessions[0], {
        "till_session_id": shop.till_session, "currency": "ZMW", "float_minor": 10_000,
        "expected_cash_minor": 14_500, "counted_cash_minor": 14_500, "variance_minor": 0,
        "opened_by_user_id": shop.cashier_user.user_id,
        "closed_by_user_id": shop.cashier_user.user_id, "variance_approval_id": "",
    });

    let returns = records(&export(&shop.owner, Export::Returns(period), 50).await);
    assert_eq!(returns.len(), 1);
    assert_record!(returns[0], {
        "return_id": returned, "sale_id": sale, "line_no": 1, "product_id": shop.soda,
        "product_name": "Soda", "quantity": 1, "amount_minor": 1_500, "currency": "ZMW",
        "reason": "Damaged", "authorized_by_user_id": shop.manager.user_id,
    });

    let refunds = records(&export(&shop.owner, Export::CashRefunds(period), 50).await);
    assert_eq!(refunds.len(), 1, "only the one paid out, not {asked}");
    assert_record!(refunds[0], {
        "return_id": returned, "sale_id": sale, "amount_minor": 1_000, "currency": "ZMW",
        "requested_by_user_id": shop.cashier_user.user_id,
        "paid_by_user_id": shop.cashier_user.user_id, "till_session_id": shop.till_session,
    });
    assert_eq!(refunds[0]["receipt_number"], returns[0]["receipt_number"]);

    let csv = export(&shop.owner, Export::Products, 50).await;
    let products = records(&csv);
    assert_eq!(products.len(), 2);
    assert_record!(products[0], {
        "product_id": shop.soda, "name": "Soda", "active": "true",
        "unit_price_minor": 1_500, "currency": "ZMW", "sku": "", "barcode": "",
    });
    assert_eq!(export(&shop.owner, Export::Products, 1).await, csv);
}

#[tokio::test]
async fn pos18_a_period_is_whole_lusaka_days_and_an_empty_export_is_its_header() {
    let shop = shop(30).await;
    let mut sales = Vec::new();
    for at in [
        "2026-03-09 21:59:59.999999+00", // the 9th in Lusaka
        "2026-03-09 22:00:00+00",        // midnight: the 10th
        "2026-03-10 21:59:59.999999+00", // still the 10th
        "2026-03-10 22:00:00+00",        // the 11th
    ] {
        let sale = sell(&shop, &[(shop.soda, 1)], 1_500).await;
        completed_at(sale, at).await;
        sales.push(sale.to_string());
    }
    let day = |from, to| Export::Sales(ReportPeriod::parse(from, to).unwrap());
    let tenth = records(&export(&shop.owner, day("2026-03-10", "2026-03-10"), 1).await);
    assert_eq!(
        tenth.iter().map(|r| &r["sale_id"]).collect::<Vec<_>>(),
        [&sales[1], &sales[2]]
    );
    assert_eq!(tenth[0]["completed_at"], "2026-03-10T00:00:00+02:00");

    let nothing = day("2026-01-01", "2026-01-31");
    assert_eq!(
        export(&shop.owner, nothing, 50).await,
        format!("{}\r\n", nothing.columns().join(","))
    );
}

#[tokio::test]
async fn r09_an_export_is_audited_before_its_first_row_with_who_what_and_period() {
    type Record = (
        String,
        String,
        Option<String>,
        Option<Uuid>,
        Option<Uuid>,
        Option<String>,
    );
    let shop = shop(40).await;
    let audits = async || -> Vec<Record> {
        sqlx::query_as(
            "SELECT action, outcome, refusal_code, actor_ref, session_ref, reason \
             FROM shared.audit_records \
             WHERE organization_id = $1 AND correlation_id = 'req-export' ORDER BY occurred_at",
        )
        .bind(shop.org.as_uuid())
        .fetch_all(&mut superuser().await)
        .await
        .unwrap()
    };
    let march = ReportPeriod::parse("2026-03-01", "2026-03-31").unwrap();
    let pool = pool().await;
    let started = RunningExport::start(
        &pool,
        &shop.owner,
        "req-export",
        Export::Sales(march),
        None,
        50,
    )
    .await;
    assert!(started.is_ok());
    let who = Some(shop.owner_user.user_id);
    let session = Some(shop.owner.session_id());
    let first: Record = (
        "export_sales".into(),
        "succeeded".into(),
        None,
        who,
        session,
        Some("2026-03-01 to 2026-03-31".into()),
    );
    assert_eq!(
        audits().await,
        std::slice::from_ref(&first),
        "no page read yet"
    );

    export(&shop.owner, Export::Products, 50).await;
    let cashier = signed_in(&pool, &shop.cashier_user, shop.org).await;
    let refusal =
        RunningExport::start(&pool, &cashier, "req-export", Export::Products, None, 50).await;
    assert_eq!(refused(refusal), "not_permitted");
    let products = |outcome: &str, code: Option<&str>, by: &SignedIn, reason: Option<&str>| {
        (
            "export_products".to_owned(),
            outcome.to_owned(),
            code.map(str::to_owned),
            Some(by.user_id()),
            Some(by.session_id()),
            reason.map(str::to_owned),
        )
    };
    assert_eq!(
        audits().await,
        [
            first,
            products("succeeded", None, &shop.owner, Some("everything")),
            products("refused", Some("not_permitted"), &cashier, None),
        ]
    );
}

#[tokio::test]
async fn dec31_owner_manager_and_finance_export_and_a_viewer_or_cashier_does_not() {
    let shop = shop(50).await;
    let pool = pool().await;
    let finance = signed_in(&pool, &member(shop.org, 53, "finance").await, shop.org).await;
    let viewer = signed_in(&pool, &member(shop.org, 54, "viewer").await, shop.org).await;
    let cashier = signed_in(&pool, &shop.cashier_user, shop.org).await;
    let period = recent().await;
    for what in [
        Export::Sales(period),
        Export::Products,
        Export::Returns(period),
        Export::CashRefunds(period),
        Export::TillSessions(period),
    ] {
        for who in [&shop.owner, &shop.manager_in, &finance] {
            let csv = export(who, what, 50).await;
            assert!(csv.starts_with(what.columns()[0]), "{csv}");
        }
        for who in [&viewer, &cashier] {
            let result = RunningExport::start(&pool, who, "req", what, None, 50).await;
            assert_eq!(refused(result), "not_permitted", "{what:?}");
        }
    }
}

#[tokio::test]
async fn r08_an_export_holds_only_its_own_organization() {
    let shop = shop(60).await;
    let sale = sell(&shop, &[(shop.soda, 1)], 1_500).await;
    let returned = give_back(&shop, sale, 1).await;
    refund(&shop, returned, 1_500).await;
    let options = options().await;
    let other = testing::seed_organization(&options, shop.owner_user.user_id, "active").await;
    let elsewhere = signed_in(&pool().await, &shop.owner_user, other).await;
    let period = recent().await;
    for what in [
        Export::Sales(period),
        Export::Products,
        Export::Returns(period),
        Export::CashRefunds(period),
    ] {
        assert!(!records(&export(&shop.owner, what, 50).await).is_empty());
        assert!(records(&export(&elsewhere, what, 50).await).is_empty());
    }
}

#[tokio::test]
async fn an_export_stops_when_its_member_may_no_longer_export() {
    let shop = shop(70).await;
    let pool = pool().await;
    let mut running =
        RunningExport::start(&pool, &shop.manager_in, "req", Export::Products, None, 1)
            .await
            .unwrap();
    assert!(running.next_page().await.unwrap().unwrap().contains("Soda"));
    let manager = shop.manager.user_id;
    testing::set_member_status(&options().await, shop.org, manager, "suspended").await;
    assert!(matches!(
        running.next_page().await,
        Err(CommandError::Refused("membership_inactive"))
    ));
}

#[tokio::test]
async fn u6_an_export_names_each_records_branch_and_can_be_limited_to_one() {
    let shop = shop(120).await;
    let pool = pool().await;
    let (first, second, there) = second_branch(&shop, 123).await;
    let here = sell(&shop, &[(shop.soda, 2)], 3_000).await;
    let elsewhere = sell_there(&shop, &there, shop.bread, 2_500).await;
    let returned = give_back(&shop, elsewhere, 1).await;
    // Paid out at the first branch's till, though the sale was made in the second.
    refund(&shop, returned, 1_000).await;
    succeeded(
        db::close_till_session(
            &pool,
            &shop.cashier,
            key(),
            "req",
            shop.till_session,
            k(12_000),
        )
        .await,
    );
    succeeded(
        db::close_till_session(&pool, &there.cashier, key(), "req", there.session, k(2_500)).await,
    );
    let period = recent().await;

    let sales = |branch| export_in(&shop.owner, Export::Sales(period), branch, 50);
    let all = records(&sales(None).await);
    assert_eq!(all.len(), 2);
    let mine = records(&sales(Some(first)).await);
    assert_eq!(mine.len(), 1);
    assert_record!(mine[0], { "sale_id": here, "branch_id": first });
    let theirs = records(&sales(Some(second)).await);
    assert_eq!(theirs.len(), 1);
    assert_record!(theirs[0], { "sale_id": elsewhere, "branch_id": second });

    let returns = |branch| export_in(&shop.owner, Export::Returns(period), branch, 50);
    assert!(records(&returns(Some(first)).await).is_empty());
    let back = records(&returns(Some(second)).await);
    assert_eq!(back.len(), 1);
    assert_record!(back[0], { "return_id": returned, "branch_id": second });

    let refunds = |branch| export_in(&shop.owner, Export::CashRefunds(period), branch, 50);
    assert!(records(&refunds(Some(second)).await).is_empty());
    let paid = records(&refunds(Some(first)).await);
    assert_eq!(paid.len(), 1);
    assert_record!(paid[0], { "branch_id": first });

    let sessions = |branch| export_in(&shop.owner, Export::TillSessions(period), branch, 50);
    assert_eq!(records(&sessions(None).await).len(), 2);
    let one = records(&sessions(Some(second)).await);
    assert_eq!(one.len(), 1);
    assert_record!(one[0], { "till_session_id": there.session, "branch_id": second });
}

#[tokio::test]
async fn u6_an_export_for_a_branch_that_is_not_the_organizations_is_refused() {
    let shop = shop(130).await;
    let pool = pool().await;
    let period = recent().await;
    let unknown = Some(Uuid::now_v7());
    for what in [
        Export::Sales(period),
        Export::Returns(period),
        Export::CashRefunds(period),
        Export::TillSessions(period),
    ] {
        let result =
            RunningExport::start(&pool, &shop.owner, "req-export", what, unknown, 50).await;
        assert_eq!(refused(result), "branch_not_found", "{what:?}");
    }
    // Nothing was exported, so the audit trail records no successful export.
    let succeeded: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM shared.audit_records \
         WHERE organization_id = $1 AND target_type = 'data_export' AND outcome = 'succeeded'",
    )
    .bind(shop.org.as_uuid())
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(
        succeeded, 0,
        "a refused export is not audited as one that happened"
    );
}

#[tokio::test]
async fn v23_the_sales_and_returns_exports_carry_the_tax_part_once_a_sale() {
    let shop = shop(900).await;
    // A sale made before any rate has no breakdown: empty, not zero.
    let before = sell(&shop, &[(shop.soda, 2)], 3_000).await;
    succeeded(
        db::create_tax_rate(
            &pool().await,
            &shop.owner,
            key(),
            "req",
            TaxRate::parse_percent("16").unwrap(),
            None,
        )
        .await,
    );
    // K55.00 at 16%: 758.62, half up 759, on a sale of two lines.
    let taxed = sell(&shop, &[(shop.soda, 2), (shop.bread, 1)], 5_500).await;
    let returned = give_back(&shop, taxed, 1).await;

    let period = recent().await;
    let sales = records(&export(&shop.owner, Export::Sales(period), 50).await);
    assert_eq!(sales.len(), 3);
    assert_record!(sales[0], { "sale_id": before, "tax_rate_percent": "", "tax_minor": "" });
    // The rate is on every line of the sale; the tax part only on its first,
    // so a column's total is the tax and nothing is counted twice.
    assert_record!(sales[1], { "sale_id": taxed, "line_no": 1, "tax_rate_percent": "16.00", "tax_minor": 759 });
    assert_record!(sales[2], { "sale_id": taxed, "line_no": 2, "tax_rate_percent": "16.00", "tax_minor": "" });

    // K15.00 back at 16%: 206.9, half up 207, as the reports have it.
    let returns = records(&export(&shop.owner, Export::Returns(period), 50).await);
    assert_eq!(returns.len(), 1);
    assert_record!(returns[0], {
        "return_id": returned, "amount_minor": 1_500,
        "tax_rate_percent": "16.00", "tax_minor": 207,
    });
}
