//! Split and recorded tenders (V25, decided 23 Dec 2026; POS-19, POS-20;
//! 04 §8.4) against real PostgreSQL with the real roles: `record_tender`
//! through the POS runner, with the split setting on and off.
//!
//! A tender is a cashier's claim about money Scanpay never touches: a
//! `recorded_external` tender is never verified and never till cash. Needs
//! `SCANPAY_TEST_ADMIN_URL`. Uses `scanpay_retail_tenders_test`.

mod common;

use common::{Shop, k, key, options, pool, recent, refused, shop, succeeded, superuser, uuid};
use scanpay_retail::{
    consumers,
    db::{self, RunningExport, SaleLineRequest, SaleReader},
    domain::{
        export::Export,
        sale::{ClientFigures, RecordedMethod, TenderIntent, TenderKind},
    },
};
use scanpay_tx::{CommandError, Completed, OutboxEvent, Outcome, testing};
use scanpay_types::IdempotencyKey;
use serde_json::Value;
use uuid::Uuid;

/// A K100 sale of four breads, open.
async fn open_sale(shop: &Shop) -> Uuid {
    let sale = Uuid::now_v7();
    let lines = [SaleLineRequest {
        product_id: shop.bread,
        quantity: 4,
    }];
    succeeded(db::create_sale(&pool().await, &shop.cashier, "req", sale, &lines).await);
    sale
}

fn cash(amount: Option<i64>, received: i64, change: i64) -> TenderIntent {
    TenderIntent {
        payable: k(10_000),
        amount: amount.map(k),
        kind: TenderKind::Cash {
            received: k(received),
            change: k(change),
        },
    }
}

fn recorded(amount: Option<i64>) -> TenderIntent {
    TenderIntent {
        payable: k(10_000),
        amount: amount.map(k),
        kind: TenderKind::Recorded {
            method: RecordedMethod::MobileMoney,
            reference: Some("MM-4471".into()),
        },
    }
}

async fn tender_with(
    shop: &Shop,
    sale: Uuid,
    key: IdempotencyKey,
    intent: TenderIntent,
    split: bool,
) -> Result<Completed, CommandError> {
    db::record_tender(
        &pool().await,
        &shop.cashier,
        key,
        "req",
        sale,
        intent,
        split,
    )
    .await
}

async fn tender(shop: &Shop, sale: Uuid, intent: TenderIntent) -> Value {
    succeeded(tender_with(shop, sale, key(), intent, true).await)
}

async fn count(sql: &'static str, id: Uuid) -> i64 {
    sqlx::query_scalar(sql)
        .bind(id)
        .fetch_one(&mut superuser().await)
        .await
        .unwrap()
}

async fn expected_cash(shop: &Shop) -> i64 {
    let current = db::current_till_session(&pool().await, &shop.cashier).await;
    expected_cash_of(current.unwrap().unwrap().till_session_id).await
}

/// The cash a till session should hold, which a cashier isn't shown.
async fn expected_cash_of(session: Uuid) -> i64 {
    sqlx::query_scalar(
        "SELECT sum(CASE WHEN kind IN ('change_out', 'refund_out', 'abandon_out') \
                         THEN -amount_minor ELSE amount_minor END)::bigint \
         FROM retail.cash_movements WHERE till_session_id = $1",
    )
    .bind(session)
    .fetch_one(&mut superuser().await)
    .await
    .unwrap()
}

/// The values of one column of `shared.outbox_events` payloads for a sale.
async fn completed_events(sale: Uuid) -> Vec<Value> {
    let rows: Vec<(String,)> = sqlx::query_as(
        "SELECT payload::text FROM shared.outbox_events \
         WHERE aggregate_id = $1 AND event_type = 'pos_sale.completed'",
    )
    .bind(sale)
    .fetch_all(&mut superuser().await)
    .await
    .unwrap();
    rows.iter()
        .map(|(text,)| serde_json::from_str(text).unwrap())
        .collect()
}

#[tokio::test]
async fn pos20_a_sale_stays_open_until_its_tenders_cover_it_and_the_last_one_completes_it() {
    let shop = shop(7_000).await;
    let sale = open_sale(&shop).await;

    let first = tender(&shop, sale, recorded(Some(4_000))).await;
    assert_eq!(first["state"], "open");
    assert_eq!(first["paid_minor"], 4_000);
    assert_eq!(first["remaining_minor"], 6_000);
    assert!(first["receipt_number"].is_null());
    assert_eq!(first["tenders"][0]["origin"], "recorded_external");
    assert_eq!(first["tenders"][0]["label"], "recorded_by_cashier");
    assert_eq!(first["tenders"][0]["method"], "mobile_money");
    assert_eq!(first["tenders"][0]["reference"], "MM-4471");
    assert_eq!(
        count(
            "SELECT count(*) FROM retail.receipts WHERE sale_id = $1",
            sale
        )
        .await,
        0
    );
    assert!(completed_events(sale).await.is_empty());

    let last = tender(&shop, sale, cash(None, 6_000, 0)).await;
    assert_eq!(last["state"], "completed");
    assert_eq!(last["paid_minor"], 10_000);
    assert_eq!(last["remaining_minor"], 0);
    assert!(last["receipt_number"].is_string());
    assert_eq!(last["tenders"].as_array().unwrap().len(), 2);
    assert!(last["tenders"][1]["label"].is_null(), "cash is not a claim");
    assert_eq!(
        count(
            "SELECT count(*) FROM retail.receipts WHERE sale_id = $1",
            sale
        )
        .await,
        1
    );
    assert_eq!(
        count(
            "SELECT version::bigint FROM retail.pos_sales WHERE id = $1",
            sale
        )
        .await,
        2
    );
}

#[tokio::test]
async fn v25_change_is_worked_out_on_the_cash_part_and_recorded_money_is_never_till_cash() {
    let shop = shop(7_010).await;
    let sale = open_sale(&shop).await;
    let before = expected_cash(&shop).await;

    tender(&shop, sale, recorded(Some(4_000))).await;
    assert_eq!(
        expected_cash(&shop).await,
        before,
        "recorded money is not in the till"
    );
    // K60 left, paid with K100: K40 change, not K100 - K100.
    tender(&shop, sale, cash(None, 10_000, 4_000)).await;
    assert_eq!(expected_cash(&shop).await, before + 6_000);

    let events = completed_events(sale).await;
    assert_eq!(events.len(), 1, "completed once");
    assert_eq!(events[0]["amount_minor"], 10_000);
    assert_eq!(events[0]["cash_minor"], 6_000);
    assert_eq!(events[0]["recorded_external_minor"], 4_000);
}

#[tokio::test]
async fn v25_a_tender_can_never_overpay_the_sale() {
    let shop = shop(7_020).await;
    let sale = open_sale(&shop).await;
    tender(&shop, sale, recorded(Some(4_000))).await;
    for intent in [recorded(Some(6_001)), cash(Some(6_001), 7_000, 999)] {
        assert_eq!(
            refused(tender_with(&shop, sale, key(), intent, true).await),
            "amount_exceeds_remaining"
        );
    }
    assert_eq!(
        refused(tender_with(&shop, sale, key(), recorded(Some(0)), true).await),
        "tender_amount_invalid"
    );
    assert_eq!(
        count(
            "SELECT count(*) FROM retail.tenders WHERE sale_id = $1",
            sale
        )
        .await,
        1
    );
}

#[tokio::test]
async fn v25_a_sale_takes_at_most_ten_tenders() {
    let shop = shop(7_030).await;
    let sale = open_sale(&shop).await;
    for _ in 0..10 {
        tender(&shop, sale, recorded(Some(100))).await;
    }
    assert_eq!(
        refused(tender_with(&shop, sale, key(), recorded(Some(100)), true).await),
        "too_many_tenders"
    );
}

#[tokio::test]
async fn v25_concurrent_tenders_cannot_overpay_or_complete_the_sale_twice() {
    let shop = shop(7_040).await;
    // Two tenders that each cover everything: one wins, one finds it closed.
    let sale = open_sale(&shop).await;
    let (a, b) = tokio::join!(
        tender_with(&shop, sale, key(), recorded(None), true),
        tender_with(&shop, sale, key(), cash(None, 10_000, 0), true),
    );
    let outcomes: Vec<String> = [a, b]
        .into_iter()
        .map(|r| match r.map(|c| c.outcome) {
            Ok(Outcome::Succeeded(_)) => "ok".to_owned(),
            Ok(Outcome::Refused(code)) => code,
            other => panic!("{other:?}"),
        })
        .collect();
    assert_eq!(
        outcomes.iter().filter(|o| *o == "ok").count(),
        1,
        "{outcomes:?}"
    );
    assert!(
        outcomes.contains(&"sale_not_open".to_owned()),
        "{outcomes:?}"
    );
    assert_eq!(
        count(
            "SELECT count(*) FROM retail.receipts WHERE sale_id = $1",
            sale
        )
        .await,
        1
    );
    assert_eq!(completed_events(sale).await.len(), 1);
    assert_eq!(
        count(
            "SELECT count(*) FROM retail.tenders WHERE sale_id = $1",
            sale
        )
        .await,
        1
    );

    // Two tenders of K70 against K100: the second finds only K30 left.
    let sale = open_sale(&shop).await;
    let (a, b) = tokio::join!(
        tender_with(&shop, sale, key(), recorded(Some(7_000)), true),
        tender_with(&shop, sale, key(), recorded(Some(7_000)), true),
    );
    let outcomes: Vec<String> = [a, b]
        .into_iter()
        .map(|r| match r.map(|c| c.outcome) {
            Ok(Outcome::Succeeded(_)) => "ok".to_owned(),
            Ok(Outcome::Refused(code)) => code,
            other => panic!("{other:?}"),
        })
        .collect();
    assert_eq!(
        outcomes.iter().filter(|o| *o == "ok").count(),
        1,
        "{outcomes:?}"
    );
    assert!(
        outcomes.contains(&"amount_exceeds_remaining".to_owned()),
        "{outcomes:?}"
    );
    let applied: i64 = sqlx::query_scalar(
        "SELECT coalesce(sum(amount_minor), 0)::bigint FROM retail.tenders WHERE sale_id = $1",
    )
    .bind(sale)
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(applied, 7_000);
}

#[tokio::test]
async fn v25_a_retried_tender_is_recorded_once_and_a_changed_one_is_refused() {
    let shop = shop(7_050).await;
    let sale = open_sale(&shop).await;
    let k1 = key();
    let first = succeeded(tender_with(&shop, sale, k1, recorded(Some(4_000)), true).await);
    let again = succeeded(tender_with(&shop, sale, k1, recorded(Some(4_000)), true).await);
    assert_eq!(first, again, "a retry returns the stored result");
    assert_eq!(
        count(
            "SELECT count(*) FROM retail.tenders WHERE sale_id = $1",
            sale
        )
        .await,
        1
    );
    // The same key with another amount, another origin or another reference.
    let other_reference = TenderIntent {
        kind: TenderKind::Recorded {
            method: RecordedMethod::MobileMoney,
            reference: Some("MM-9999".into()),
        },
        ..recorded(Some(4_000))
    };
    for intent in [
        recorded(Some(3_000)),
        cash(Some(4_000), 4_000, 0),
        other_reference,
    ] {
        let result = tender_with(&shop, sale, k1, intent.clone(), true).await;
        assert!(
            matches!(result, Err(CommandError::IdempotencyConflict)),
            "{intent:?}: {result:?}"
        );
    }
    assert_eq!(
        count(
            "SELECT count(*) FROM retail.tenders WHERE sale_id = $1",
            sale
        )
        .await,
        1
    );

    // A retry after the sale completed still answers as first told: open.
    tender(&shop, sale, recorded(None)).await;
    let late = succeeded(tender_with(&shop, sale, k1, recorded(Some(4_000)), true).await);
    assert_eq!(late["state"], "open");
    assert_eq!(
        count(
            "SELECT count(*) FROM retail.tenders WHERE sale_id = $1",
            sale
        )
        .await,
        2
    );
}

#[tokio::test]
async fn v25_a_new_key_is_a_new_tender_that_can_still_only_cover_what_is_left() {
    let shop = shop(7_060).await;
    let sale = open_sale(&shop).await;
    tender(&shop, sale, recorded(Some(6_000))).await;
    // The same request under a new key is a new tender, for what's left only.
    assert_eq!(
        refused(tender_with(&shop, sale, key(), recorded(Some(6_000)), true).await),
        "amount_exceeds_remaining"
    );
    tender(&shop, sale, recorded(Some(4_000))).await;
    // Covered: a third copy of the same request finds the sale closed.
    assert_eq!(
        refused(tender_with(&shop, sale, key(), recorded(Some(4_000)), true).await),
        "sale_not_open"
    );
    assert_eq!(
        count(
            "SELECT count(*) FROM retail.tenders WHERE sale_id = $1",
            sale
        )
        .await,
        2
    );
}

#[tokio::test]
async fn v25_with_the_setting_off_the_whole_cash_tender_works_as_before() {
    let shop = shop(7_070).await;
    let sale = open_sale(&shop).await;
    let pool = pool().await;
    for (intent, code) in [
        (recorded(None), "tender_kind_disabled"),
        (cash(Some(4_000), 4_000, 0), "tender_kind_disabled"),
    ] {
        assert_eq!(
            refused(tender_with(&shop, sale, key(), intent, false).await),
            code
        );
    }
    assert_eq!(
        count(
            "SELECT count(*) FROM retail.tenders WHERE sale_id = $1",
            sale
        )
        .await,
        0
    );
    let figures = ClientFigures {
        payable: k(10_000),
        cash_received: k(12_000),
        change: k(2_000),
    };
    let done = succeeded(db::tender_sale(&pool, &shop.cashier, key(), "req", sale, figures).await);
    assert_eq!(done["state"], "completed");
    // The Phase 1 shape stays: the one tender, and no recorded money.
    assert_eq!(done["tender"]["origin"], "cash");
    assert_eq!(done["tender"]["amount_minor"], 10_000);
    assert_eq!(done["tender"]["cash_received_minor"], 12_000);
    assert_eq!(done["tender"]["change_minor"], 2_000);
    let events = completed_events(sale).await;
    assert_eq!(events[0]["cash_minor"], 10_000);
    assert_eq!(events[0]["recorded_external_minor"], 0);
}

#[tokio::test]
async fn v25_a_sale_with_a_recorded_tender_is_never_silently_abandoned() {
    let shop = shop(7_080).await;
    let pool = pool().await;
    let sale = open_sale(&shop).await;
    tender(&shop, sale, cash(Some(3_000), 3_000, 0)).await;
    tender(&shop, sale, recorded(Some(2_000))).await;
    assert_eq!(
        refused(db::void_sale(&pool, &shop.cashier, key(), "req", sale, "left").await),
        "sale_has_recorded_tender"
    );
    let still = db::read_sale(&pool, db::SaleReader::Terminal(&shop.cashier), sale)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(still["state"], "open");
    assert_eq!(still["paid_minor"], 5_000);
}

#[tokio::test]
async fn v25_a_cash_only_partial_sale_is_abandoned_with_its_cash_handed_back() {
    let shop = shop(7_090).await;
    let pool = pool().await;
    let sale = open_sale(&shop).await;
    let before = expected_cash(&shop).await;
    tender(&shop, sale, cash(Some(3_000), 5_000, 2_000)).await;
    assert_eq!(expected_cash(&shop).await, before + 3_000);

    let voided = succeeded(db::void_sale(&pool, &shop.cashier, key(), "req", sale, "left").await);
    assert_eq!(voided["state"], "voided");
    assert_eq!(
        expected_cash(&shop).await,
        before,
        "the cash went back to the customer"
    );
    let handed: i64 = sqlx::query_scalar(
        "SELECT coalesce(sum(amount_minor), 0)::bigint FROM retail.cash_movements \
         WHERE source_ref = $1 AND kind = 'abandon_out'",
    )
    .bind(sale)
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(handed, 3_000);
    assert!(completed_events(sale).await.is_empty());
    // The voided sale never took stock or counted in reports.
    assert_eq!(
        refused(tender_with(&shop, sale, key(), cash(None, 10_000, 0), true).await),
        "sale_not_open"
    );
}

#[tokio::test]
async fn v25_a_till_session_does_not_close_while_a_partly_paid_sale_is_open() {
    let shop = shop(7_100).await;
    let pool = pool().await;
    let sale = open_sale(&shop).await;
    tender(&shop, sale, recorded(Some(4_000))).await;
    let session = shop.till_session;
    assert_eq!(
        refused(
            db::close_till_session(&pool, &shop.cashier, key(), "req", session, k(10_000)).await
        ),
        "open_sales_remain"
    );
    tender(&shop, sale, recorded(None)).await;
    // Completed: the session closes, and expected cash counts only the float.
    let closed = succeeded(
        db::close_till_session(&pool, &shop.cashier, key(), "req", session, k(10_000)).await,
    );
    assert_eq!(closed["state"], "closed");
    assert_eq!(uuid(&closed, "till_session_id"), session);
}

#[tokio::test]
async fn v25_a_recorded_tender_is_audited_as_one_and_cash_keeps_its_own_action() {
    let shop = shop(7_110).await;
    let sale = open_sale(&shop).await;
    tender(&shop, sale, recorded(Some(4_000))).await;
    tender(&shop, sale, cash(None, 6_000, 0)).await;
    let actions: Vec<(String,)> = sqlx::query_as(
        "SELECT action FROM shared.audit_records \
         WHERE organization_id = $1 AND action IN ('tender_sale', 'record_external_tender') \
           AND outcome = 'succeeded' ORDER BY occurred_at",
    )
    .bind(shop.org.as_uuid())
    .fetch_all(&mut superuser().await)
    .await
    .unwrap();
    let actions: Vec<_> = actions.into_iter().map(|(a,)| a).collect();
    assert_eq!(actions, ["record_external_tender", "tender_sale"]);
}

#[tokio::test]
async fn v25_only_the_till_sessions_opener_at_its_till_records_a_tender() {
    let shop = shop(7_120).await;
    let sale = open_sale(&shop).await;
    // Another cashier at the same till is not the opener (as for cash).
    let other_user = common::member(shop.org, 7_130, "cashier").await;
    let till: Uuid = sqlx::query_scalar("SELECT till_id FROM retail.till_sessions WHERE id = $1")
        .bind(shop.till_session)
        .fetch_one(&mut superuser().await)
        .await
        .unwrap();
    let other = common::at_till(&pool().await, &other_user, shop.org, till).await;
    let result = db::record_tender(
        &pool().await,
        &other,
        key(),
        "req",
        sale,
        recorded(Some(1_000)),
        true,
    )
    .await;
    assert_eq!(refused(result), "not_permitted");
    assert_eq!(
        count(
            "SELECT count(*) FROM retail.tenders WHERE sale_id = $1",
            sale
        )
        .await,
        0
    );
}

/// Everything below the cap needs refunds: a K100 sale of four breads paid
/// K40 recorded and K60 cash.
async fn split_paid_sale(shop: &Shop) -> Uuid {
    let sale = open_sale(shop).await;
    tender(shop, sale, recorded(Some(4_000))).await;
    tender(shop, sale, cash(None, 6_000, 0)).await;
    sale
}

#[tokio::test]
async fn v25_cash_refunds_stay_capped_at_the_cash_a_sale_kept_across_partial_returns() {
    let shop = shop(7_140).await;
    let pool = pool().await;
    let sale = split_paid_sale(&shop).await;
    let ask = |returned: Uuid, amount: i64| {
        let pool = pool.clone();
        let cashier = &shop.cashier;
        async move { db::request_cash_refund(&pool, cashier, key(), "req", returned, k(amount)).await }
    };
    // Two partial returns: one bread (K25), then two (K50), K75 in all.
    let one = common::give_back(&shop, sale, 1).await;
    let two = common::give_back(&shop, sale, 2).await;
    // K25 of the return is within the K60 of cash the sale kept.
    succeeded(ask(one, 2_500).await);
    // The second return's K50 refunded in cash would take K75 of K60.
    assert_eq!(refused(ask(two, 3_500 + 1).await), "exceeds_cash_paid");
    // What is left of the cap (K35) is still available.
    succeeded(ask(two, 3_500).await);
    // And the cap is gone: another refund of any size is refused.
    let three = common::give_back(&shop, sale, 1).await;
    assert_eq!(refused(ask(three, 1).await), "exceeds_cash_paid");
}

#[tokio::test]
async fn v25_a_sale_paid_wholly_in_recorded_money_pays_no_cash_refund() {
    let shop = shop(7_150).await;
    let pool = pool().await;
    let sale = open_sale(&shop).await;
    tender(&shop, sale, recorded(None)).await;
    let returned = common::give_back(&shop, sale, 1).await;
    assert_eq!(
        refused(db::request_cash_refund(&pool, &shop.cashier, key(), "req", returned, k(1)).await),
        "exceeds_cash_paid"
    );
}

/// Counts the organization's completed sales in the reports, as the worker
/// does: each event twice, to show a repeat is harmless.
async fn deliver(shop: &Shop) {
    type Row = (Uuid, String, i32, String, String, Uuid, i64, String, String);
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT event_id, event_type, event_version, producer, aggregate_type, aggregate_id, \
                aggregate_version, correlation_id, payload::text \
         FROM shared.outbox_events WHERE organization_id = $1 \
           AND event_type = 'pos_sale.completed' ORDER BY occurred_at",
    )
    .bind(shop.org.as_uuid())
    .fetch_all(&mut superuser().await)
    .await
    .unwrap();
    let worker = testing::worker_pool(&options().await, 2).await;
    for r in rows {
        let event = OutboxEvent {
            event_id: r.0,
            event_type: r.1,
            event_version: r.2,
            producer: r.3,
            organization_id: Some(shop.org),
            aggregate_type: r.4,
            aggregate_id: r.5,
            aggregate_version: r.6,
            correlation_id: r.7,
            payload: serde_json::from_str(&r.8).unwrap(),
            attempts: 0,
        };
        for _ in 0..2 {
            consumers::count_in_reports(&worker, &event).await.unwrap();
        }
    }
}

/// A K100 split sale (K40 recorded, K60 cash) and a K30 cash one.
async fn split_and_cash_sales(shop: &Shop) -> (Uuid, Uuid) {
    let split = split_paid_sale(shop).await;
    let cash_sale = common::sell(shop, &[(shop.soda, 2)], 3_000).await;
    (split, cash_sale)
}

#[tokio::test]
async fn v25_reports_total_what_cashiers_recorded_apart_from_sales() {
    let shop = shop(7_160).await;
    let pool = pool().await;
    split_and_cash_sales(&shop).await;
    deliver(&shop).await;

    let days = db::sales_report(&pool, &shop.owner, recent().await, None)
        .await
        .unwrap();
    let today = days.last().unwrap();
    assert_eq!(today["sales_count"], 2);
    assert_eq!(today["sales_minor"], 13_000, "sales stay counted in full");
    assert_eq!(today["recorded_external_minor"], 4_000);

    let page = db::cashiers_report(&pool, &shop.owner, recent().await, None, None, 50)
        .await
        .unwrap();
    assert_eq!(page.rows.len(), 1);
    assert_eq!(page.rows[0]["sales_minor"], 13_000);
    assert_eq!(page.rows[0]["recorded_external_minor"], 4_000);
}

#[tokio::test]
async fn v25_the_sales_export_lists_a_split_sale_once_per_line_and_says_how_it_was_paid() {
    let shop = shop(7_170).await;
    let (split, cash_sale) = split_and_cash_sales(&shop).await;
    let recorded_sale = open_sale(&shop).await;
    tender(&shop, recorded_sale, recorded(None)).await;

    let mut running = RunningExport::start(
        &pool().await,
        &shop.owner,
        "req-export",
        Export::Sales(recent().await),
        None,
        50,
    )
    .await
    .unwrap();
    let mut csv = String::new();
    while let Some(page) = running.next_page().await.unwrap() {
        csv += &page;
    }
    let mut lines = csv.split_terminator("\r\n");
    let header: Vec<&str> = lines.next().unwrap().split(',').collect();
    let column = |name: &str| header.iter().position(|h| *h == name).unwrap();
    let rows: Vec<Vec<&str>> = lines.map(|l| l.split(',').collect()).collect();
    // Three sales of one line each, however many tenders they took.
    assert_eq!(rows.len(), 3, "{csv}");
    let of = |sale: Uuid| {
        rows.iter()
            .find(|r| r[column("sale_id")] == sale.to_string())
            .unwrap()
    };
    let split_row = of(split);
    assert_eq!(split_row[column("tender_origin")], "split");
    assert_eq!(split_row[column("cash_minor")], "6000");
    assert_eq!(split_row[column("recorded_external_minor")], "4000");
    let cash_row = of(cash_sale);
    assert_eq!(cash_row[column("tender_origin")], "cash");
    assert_eq!(cash_row[column("cash_minor")], "3000");
    assert_eq!(cash_row[column("recorded_external_minor")], "0");
    let recorded_row = of(recorded_sale);
    assert_eq!(recorded_row[column("tender_origin")], "recorded_external");
    assert_eq!(recorded_row[column("cash_minor")], "0");
    assert_eq!(recorded_row[column("recorded_external_minor")], "10000");
}

#[tokio::test]
async fn v25_a_receipt_lists_each_tender_and_labels_what_the_cashier_recorded() {
    let shop = shop(7_180).await;
    let pool = pool().await;
    let sale = split_paid_sale(&shop).await;
    let done = db::read_sale(&pool, SaleReader::Terminal(&shop.cashier), sale)
        .await
        .unwrap()
        .unwrap();
    let number = done["receipt_number"].as_str().unwrap().to_owned();
    let receipt = db::read_receipt(&pool, SaleReader::Member(&shop.owner), &number)
        .await
        .unwrap()
        .unwrap();
    let tenders = receipt["tenders"].as_array().unwrap();
    assert_eq!(tenders.len(), 2);
    assert_eq!(tenders[0]["origin"], "recorded_external");
    assert_eq!(tenders[0]["label"], "recorded_by_cashier");
    assert_eq!(tenders[1]["origin"], "cash");
    assert!(
        receipt["tender"].is_null(),
        "no one tender stands for a split sale"
    );
    // A whole cash sale keeps its single `tender`.
    let plain = common::sell(&shop, &[(shop.soda, 1)], 1_500).await;
    let plain = db::read_sale(&pool, SaleReader::Terminal(&shop.cashier), plain)
        .await
        .unwrap()
        .unwrap();
    let receipt = db::read_receipt(
        &pool,
        SaleReader::Member(&shop.owner),
        plain["receipt_number"].as_str().unwrap(),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(receipt["tender"]["origin"], "cash");
    assert_eq!(receipt["tenders"].as_array().unwrap().len(), 1);
}

/// Abandoning a partly paid sale hands its cash back, so the till must still
/// hold it: a refund paid out of this session (for an earlier session's
/// sale) may already have spent it. Expected cash never goes below zero
/// (04 §8.4).
#[tokio::test]
async fn v25_abandoning_cash_the_till_no_longer_holds_is_refused_insufficient_cash() {
    let shop = shop(7_190).await;
    let pool = pool().await;
    // A completed sale in the first session, then that session is closed and
    // the till is opened again with no float.
    let earlier = common::sell(&shop, &[(shop.bread, 4)], 10_000).await;
    succeeded(
        db::close_till_session(
            &pool,
            &shop.cashier,
            key(),
            "req",
            shop.till_session,
            k(20_000),
        )
        .await,
    );
    succeeded(
        db::open_till_session(
            &pool,
            &shop.cashier,
            key(),
            "req",
            till_of(&shop).await,
            k(0),
        )
        .await,
    );
    let sale = open_sale(&shop).await;
    tender(&shop, sale, cash(Some(3_000), 3_000, 0)).await;
    assert_eq!(expected_cash(&shop).await, 3_000);

    // The earlier sale's goods come back and 3,000 of it is paid out of the
    // till, leaving nothing in it.
    let returned = common::give_back(&shop, earlier, 4).await;
    common::refund(&shop, returned, 3_000).await;
    assert_eq!(expected_cash(&shop).await, 0);

    assert_eq!(
        refused(db::void_sale(&pool, &shop.cashier, key(), "req", sale, "left").await),
        "insufficient_cash"
    );
    assert_eq!(expected_cash(&shop).await, 0, "nothing was handed back");
    let still = db::read_sale(&pool, db::SaleReader::Terminal(&shop.cashier), sale)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(still["state"], "open", "the sale stays open");

    // With the cash back in the till the same void goes through.
    let top_up = open_sale(&shop).await;
    tender(&shop, top_up, cash(Some(3_000), 3_000, 0)).await;
    succeeded(db::void_sale(&pool, &shop.cashier, key(), "req", sale, "left").await);
    assert_eq!(expected_cash(&shop).await, 0);
}

async fn till_of(shop: &Shop) -> Uuid {
    sqlx::query_scalar("SELECT till_id FROM retail.till_sessions WHERE id = $1")
        .bind(shop.till_session)
        .fetch_one(&mut superuser().await)
        .await
        .unwrap()
}
