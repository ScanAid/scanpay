//! V5, POS-14, POS-15 (task 47 of the project manager's list, 2 Jan 2027: "it
//! works as Retail refunds do"): a cashier at a till names dishes of a paid
//! Restaurant bill, how many and why (`refund.request`); workflow's approval
//! decides it (`approval.decided`, kind `bill_refund`); the opener of an open
//! till session pays it out (`till.operate`). The bill never changes. No dish
//! goes back more often than it was billed, and no more cash than the bill
//! kept. The parts of an equal split are refunded together. A paid-out refund
//! counts in the reports once: the dishes against the bill's branch and who
//! approved it, the cash against the branch and the cashier that paid it out.
//! Against real PostgreSQL with the real roles.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL`. Uses
//! `scanpay_retail_restaurant_bill_refunds_test`.

use std::collections::BTreeMap;

use scanpay_retail::{
    consumers,
    db::{self, RunningExport, SaleReader},
    domain::{
        export::Export,
        restaurant_bill::BillSplit,
        restaurant_bill_refund::RefundedDish,
        restaurant_bill_share::ShareRequest,
        sale::{RecordedMethod, TenderIntent, TenderKind},
        tax::{self, TaxRate},
    },
};
use scanpay_tx::{Cashier, CommandError, Completed, OutboxEvent, SignedIn, testing};
use scanpay_types::{OrganizationId, Product};
use serde_json::{Value, json};
use uuid::Uuid;

mod common;
use common::{
    at_till, k, key, member, on_hand, options, pool, product, recent, refused, signed_in,
    succeeded, superuser, user, uuid,
};

struct Cafe {
    org: OrganizationId,
    owner: SignedIn,
    /// Opened the till session with K100: takes payments, pays refunds out.
    host: Cashier,
    /// Another cashier at the till: produces bills and asks for refunds.
    waiter: Cashier,
    manager: Uuid,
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
    let host = at_till(&pool, &member(org, n + 1, "cashier").await, org, till).await;
    let waiter = at_till(&pool, &member(org, n + 2, "cashier").await, org, till).await;
    succeeded(db::open_till_session(&pool, &host, key(), "req", till, k(10_000)).await);
    Cafe {
        org,
        owner: signed_in(&pool, &owner_user, org).await,
        host,
        waiter,
        manager: member(org, n + 3, "manager").await.user_id,
        soda: product(org, "Soda", 1_500).await,
        bread: product(org, "Bread", 2_500).await,
    }
}

/// An open order with two sodas (line 1) and a bread (line 2), K55.
async fn new_order(cafe: &Cafe) -> Uuid {
    let pool = pool().await;
    let order = Uuid::now_v7();
    succeeded(db::open_order(&pool, &cafe.waiter, "req", order, None).await);
    succeeded(db::add_order_line(&pool, &cafe.waiter, key(), "req", order, cafe.soda, 2).await);
    succeeded(db::add_order_line(&pool, &cafe.waiter, key(), "req", order, cafe.bread, 1).await);
    order
}

/// That order's bill, not yet paid.
async fn billed(cafe: &Cafe) -> Uuid {
    let order = new_order(cafe).await;
    uuid(
        &succeeded(db::produce_bill(&pool().await, &cafe.waiter, key(), "req", order).await),
        "bill_id",
    )
}

/// That order split: its parts' ids and totals, in part order.
async fn split(cafe: &Cafe, how: BillSplit) -> Vec<(Uuid, i64)> {
    let order = new_order(cafe).await;
    let result = succeeded(
        db::produce_split_bill(&pool().await, &cafe.waiter, key(), "req", order, how).await,
    );
    result["bills"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| (uuid(b, "bill_id"), b["total_minor"].as_i64().unwrap()))
        .collect()
}

fn cash(payable: i64, received: i64) -> TenderIntent {
    TenderIntent {
        payable: k(payable),
        amount: None,
        kind: TenderKind::Cash {
            received: k(received),
            change: k(0),
        },
    }
}

fn card(payable: i64, amount: Option<i64>) -> TenderIntent {
    TenderIntent {
        payable: k(payable),
        amount: amount.map(k),
        kind: TenderKind::Recorded {
            method: RecordedMethod::Card,
            reference: None,
        },
    }
}

async fn tender(cafe: &Cafe, bill: Uuid, intent: TenderIntent) {
    succeeded(db::tender_bill(&pool().await, &cafe.host, key(), "req", bill, intent, true).await);
}

/// The order's whole bill, paid in cash.
async fn paid(cafe: &Cafe) -> Uuid {
    let bill = billed(cafe).await;
    tender(cafe, bill, cash(5_500, 5_500)).await;
    bill
}

/// That order with one more bread, split by lines so that one part is the
/// order's K55, paid K35 by card and K20 in cash, and the other the extra
/// bread, K25 by card: a whole bill is no longer paid partly in cash (V32).
async fn paid_partly_by_card(cafe: &Cafe) -> Uuid {
    let pool = pool().await;
    let order = new_order(cafe).await;
    succeeded(db::add_order_line(&pool, &cafe.waiter, key(), "req", order, cafe.bread, 1).await);
    let how = BillSplit::Lines(vec![vec![1, 2], vec![3]]);
    let split =
        succeeded(db::produce_split_bill(&pool, &cafe.waiter, key(), "req", order, how).await);
    let (bill, extra) = (
        uuid(&split["bills"][0], "bill_id"),
        uuid(&split["bills"][1], "bill_id"),
    );
    tender(cafe, bill, card(5_500, Some(3_500))).await;
    tender(cafe, bill, cash(5_500, 2_000)).await;
    tender(cafe, extra, card(2_500, None)).await;
    bill
}

const SODA: u16 = 1;
const BREAD: u16 = 2;

fn dishes(dishes: &[(u16, u32)]) -> Vec<RefundedDish> {
    dishes
        .iter()
        .map(|&(line_no, quantity)| RefundedDish { line_no, quantity })
        .collect()
}

async fn ask(who: &Cashier, bill: Uuid, what: &[(u16, u32)]) -> Result<Completed, CommandError> {
    db::request_bill_refund(
        &pool().await,
        who,
        key(),
        "req",
        bill,
        dishes(what),
        "cold food",
    )
    .await
}

async fn asked(cafe: &Cafe, bill: Uuid, what: &[(u16, u32)]) -> Uuid {
    uuid(&succeeded(ask(&cafe.waiter, bill, what).await), "refund_id")
}

async fn pay_out(who: &Cashier, refund: Uuid) -> Result<Completed, CommandError> {
    db::execute_bill_refund(&pool().await, who, key(), "req", refund).await
}

/// workflow's `approval.decided` for the refund, delivered twice (a
/// redelivery replays).
async fn decided(cafe: &Cafe, refund: Uuid, status: &str) {
    let approval = Uuid::now_v7();
    let event = OutboxEvent {
        event_id: Uuid::now_v7(),
        event_type: "approval.decided".to_owned(),
        event_version: 1,
        producer: "workflow".to_owned(),
        organization_id: Some(cafe.org),
        aggregate_type: "approval_request".to_owned(),
        aggregate_id: approval,
        aggregate_version: 2,
        correlation_id: "req-decided".to_owned(),
        payload: json!({
            "approval_id": approval,
            "kind": "bill_refund",
            "subject_id": refund,
            "subject_ref": refund,
            "status": status,
            "decided_by_user_id": cafe.manager,
        }),
        attempts: 0,
    };
    let pool = pool().await;
    consumers::approval_decided(&pool, &event).await.unwrap();
    consumers::approval_decided(&pool, &event).await.unwrap();
}

/// Asked for, approved and paid out of the host's till.
async fn refunded(cafe: &Cafe, bill: Uuid, what: &[(u16, u32)]) -> Uuid {
    let refund = asked(cafe, bill, what).await;
    decided(cafe, refund, "approved").await;
    succeeded(pay_out(&cafe.host, refund).await);
    refund
}

async fn read_bill(cafe: &Cafe, bill: Uuid) -> Value {
    db::get_bill(&pool().await, &cafe.waiter, bill)
        .await
        .unwrap()
        .unwrap()
}

/// What the host's drawer should hold now.
async fn expected_cash(cafe: &Cafe) -> i64 {
    sqlx::query_scalar(
        "SELECT sum(CASE WHEN kind IN ('change_out', 'refund_out') THEN -amount_minor \
                         ELSE amount_minor END)::bigint \
         FROM retail.cash_movements WHERE organization_id = $1 AND till_session_id = \
           (SELECT id FROM retail.till_sessions WHERE till_id = $2)",
    )
    .bind(cafe.org.as_uuid())
    .bind(cafe.host.till_id())
    .fetch_one(&mut superuser().await)
    .await
    .unwrap()
}

/// The organization's events of these types, as published.
async fn published(org: OrganizationId, types: &[&str]) -> Vec<OutboxEvent> {
    type Row = (Uuid, String, i32, String, String, Uuid, i64, String, String);
    let types: Vec<String> = types.iter().map(ToString::to_string).collect();
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT event_id, event_type, event_version, producer, aggregate_type, aggregate_id, \
                aggregate_version, correlation_id, payload::text \
         FROM shared.outbox_events WHERE organization_id = $1 AND event_type = ANY($2) \
         ORDER BY occurred_at",
    )
    .bind(org.as_uuid())
    .bind(types)
    .fetch_all(&mut superuser().await)
    .await
    .unwrap();
    rows.into_iter()
        .map(|r| OutboxEvent {
            event_id: r.0,
            event_type: r.1,
            event_version: r.2,
            producer: r.3,
            organization_id: Some(org),
            aggregate_type: r.4,
            aggregate_id: r.5,
            aggregate_version: r.6,
            correlation_id: r.7,
            payload: serde_json::from_str(&r.8).unwrap(),
            attempts: 0,
        })
        .collect()
}

/// Delivers the bills and refunds to the reports as the worker would, twice.
async fn deliver(org: OrganizationId) {
    let pool = testing::worker_pool(&options().await, 2).await;
    for event in published(org, &["restaurant_bill.completed", "bill_refund.executed"]).await {
        for _ in 0..2 {
            consumers::count_in_reports(&pool, &event).await.unwrap();
        }
    }
}

async fn sales(cafe: &Cafe, branch: Option<Uuid>) -> Vec<Value> {
    db::sales_report(&pool().await, &cafe.owner, recent().await, branch)
        .await
        .unwrap()
}

fn sum(rows: &[Value], field: &str) -> i64 {
    rows.iter().map(|r| r[field].as_i64().unwrap()).sum()
}

#[tokio::test]
async fn pos14_dishes_of_a_paid_bill_are_refunded_and_the_bill_never_changes() {
    let cafe = cafe(100).await;
    let pool = pool().await;
    succeeded(db::start_stock_tracking(&pool, &cafe.owner, key(), "req", cafe.soda, 10).await);
    let bill = paid(&cafe).await;
    assert_eq!(on_hand(cafe.org, cafe.soda).await, 8);
    let before = read_bill(&cafe, bill).await;
    assert_eq!(before["refunds"], json!([]));
    assert_eq!(
        before["refundable_lines"],
        json!([
            { "line_no": 1, "product_id": cafe.soda, "product_name": "Soda",
              "unit_price_minor": 1_500, "quantity": 2, "refundable_quantity": 2 },
            { "line_no": 2, "product_id": cafe.bread, "product_name": "Bread",
              "unit_price_minor": 2_500, "quantity": 1, "refundable_quantity": 1 },
        ])
    );

    let same = key();
    let request = |what: &[(u16, u32)], reason: &'static str| {
        db::request_bill_refund(&pool, &cafe.waiter, same, "req", bill, dishes(what), reason)
    };
    let first = succeeded(request(&[(SODA, 1), (BREAD, 1)], " cold food ").await);
    assert_eq!(first["state"], "requested");
    assert_eq!(first["bill_id"], bill.to_string());
    assert_eq!(first["value_minor"], 4_000);
    assert_eq!(first["amount_minor"], 4_000);
    assert_eq!(first["reason"], "cold food");
    assert_eq!(
        first["requested_by_user_id"],
        cafe.waiter.user_id().to_string()
    );
    assert_eq!(
        first["lines"],
        json!([
            { "line_no": 1, "product_id": cafe.soda, "product_name": "Soda",
              "unit_price_minor": 1_500, "quantity": 1, "amount_minor": 1_500 },
            { "line_no": 2, "product_id": cafe.bread, "product_name": "Bread",
              "unit_price_minor": 2_500, "quantity": 1, "amount_minor": 2_500 },
        ])
    );
    let again = request(&[(SODA, 1), (BREAD, 1)], "cold food")
        .await
        .unwrap();
    assert!(again.replayed, "the same key asks once");
    for (what, reason) in [
        (&[(SODA, 2), (BREAD, 1)][..], "cold food"),
        (&[(SODA, 1), (BREAD, 1)][..], "late"),
    ] {
        assert!(matches!(
            request(what, reason).await,
            Err(CommandError::IdempotencyConflict)
        ));
    }

    let refund = uuid(&first, "refund_id");
    let wanted = published(cafe.org, &["bill_refund.requested"]).await;
    assert_eq!(wanted.len(), 1);
    assert_eq!(wanted[0].payload["refund_id"], refund.to_string());
    assert_eq!(wanted[0].payload["amount_minor"], 4_000);
    assert_eq!(
        wanted[0].payload["requested_by_user_id"],
        cafe.waiter.user_id().to_string()
    );

    assert_eq!(
        refused(pay_out(&cafe.host, refund).await),
        "refund_not_authorized"
    );
    decided(&cafe, refund, "approved").await;
    let once = key();
    let out = succeeded(db::execute_bill_refund(&pool, &cafe.host, once, "req", refund).await);
    assert_eq!(out["state"], "executed");
    assert_eq!(out["decided_by_user_id"], cafe.manager.to_string());
    assert_eq!(out["executed_by_user_id"], cafe.host.user_id().to_string());
    let replay = db::execute_bill_refund(&pool, &cafe.host, once, "req", refund)
        .await
        .unwrap();
    assert!(replay.replayed);
    assert_eq!(
        refused(pay_out(&cafe.host, refund).await),
        "refund_not_authorized",
        "paid out once"
    );
    assert_eq!(expected_cash(&cafe).await, 10_000 + 5_500 - 4_000);
    assert_eq!(on_hand(cafe.org, cafe.soda).await, 8, "the dish was made");

    // The bill is as it was, with its refund shown beside it.
    let mut after = read_bill(&cafe, bill).await;
    assert_eq!(after["refunds"], json!([out]));
    assert_eq!(after["refundable_lines"][0]["refundable_quantity"], 1);
    assert_eq!(after["refundable_lines"][1]["refundable_quantity"], 0);
    after["refunds"] = before["refunds"].clone();
    after["refundable_lines"] = before["refundable_lines"].clone();
    assert_eq!(after, before);
    // So is its receipt, by its number.
    let receipt = db::read_bill_receipt(
        &pool,
        SaleReader::Member(&cafe.owner),
        before["receipt_number"].as_str().unwrap(),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(receipt["refunds"], json!([out]));
    for reader in [
        SaleReader::Member(&cafe.owner),
        SaleReader::Terminal(&cafe.waiter),
    ] {
        assert_eq!(
            db::read_bill_refund(&pool, reader, refund).await.unwrap(),
            Some(out.clone())
        );
    }

    // Every step is audited with who did it; the reason is on the refund.
    let audited: Vec<(String, Option<Uuid>)> = sqlx::query_as(
        "SELECT action, actor_ref FROM shared.audit_records \
         WHERE organization_id = $1 AND target_type = 'restaurant_bill_refund' \
           AND target_id = $2 AND outcome = 'succeeded' ORDER BY occurred_at",
    )
    .bind(cafe.org.as_uuid())
    .bind(refund)
    .fetch_all(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(
        audited,
        [
            ("request_bill_refund".into(), Some(cafe.waiter.user_id())),
            ("record_bill_refund_decision".into(), None),
            ("execute_bill_refund".into(), Some(cafe.host.user_id())),
        ]
    );
}

#[tokio::test]
async fn pos14_of_two_refunds_of_the_same_dish_at_once_only_one_succeeds() {
    let cafe = cafe(110).await;
    let bill = paid(&cafe).await;
    let (one, other) = tokio::join!(
        ask(&cafe.waiter, bill, &[(BREAD, 1)]),
        ask(&cafe.host, bill, &[(BREAD, 1)])
    );
    let results = [one.unwrap(), other.unwrap()];
    let won = results
        .iter()
        .filter(|r| matches!(r.outcome, scanpay_tx::Outcome::Succeeded(_)))
        .count();
    assert_eq!(won, 1, "{results:?}");
    assert!(
        results.iter().any(|r| matches!(
            &r.outcome,
            scanpay_tx::Outcome::Refused(code) if code.as_str() == "exceeds_returnable"
        )),
        "{results:?}"
    );
}

#[tokio::test]
async fn pos15_a_bill_paid_partly_by_card_refunds_no_more_than_its_cash() {
    let cafe = cafe(120).await;
    let bill = paid_partly_by_card(&cafe).await;

    let first = succeeded(ask(&cafe.waiter, bill, &[(BREAD, 1)]).await);
    assert_eq!(first["value_minor"], 2_500);
    assert_eq!(first["amount_minor"], 2_000, "the rest was paid by card");
    // A rejected refund frees its cash and its dishes.
    decided(&cafe, uuid(&first, "refund_id"), "rejected").await;
    assert_eq!(
        refused(pay_out(&cafe.host, uuid(&first, "refund_id")).await),
        "refund_not_authorized"
    );
    refunded(&cafe, bill, &[(SODA, 1)]).await;
    let rest = succeeded(ask(&cafe.waiter, bill, &[(BREAD, 1)]).await);
    assert_eq!(rest["amount_minor"], 500, "what the first left of K20");
    decided(&cafe, uuid(&rest, "refund_id"), "approved").await;
    assert_eq!(
        refused(ask(&cafe.waiter, bill, &[(SODA, 1)]).await),
        "exceeds_cash_paid",
        "approved refunds hold all of it"
    );
}

/// A refund's cash is fixed when it is asked for and its dishes are used up,
/// so one is never cut short by another that may yet be rejected (review of
/// task 47, 2 Jan 2027).
#[tokio::test]
async fn pos15_a_refund_waits_for_another_that_may_yet_free_its_cash() {
    let cafe = cafe(125).await;
    let bill = paid_partly_by_card(&cafe).await;
    // K20 in cash: a soda holds K15 of it, then both wait for a manager.
    let soda = asked(&cafe, bill, &[(SODA, 1)]).await;
    assert_eq!(
        refused(ask(&cafe.waiter, bill, &[(BREAD, 1)]).await),
        "other_refund_pending",
        "not cut to K5 for good"
    );
    decided(&cafe, soda, "rejected").await;
    let bread = succeeded(ask(&cafe.waiter, bill, &[(BREAD, 1)]).await);
    assert_eq!(bread["amount_minor"], 2_000, "all the cash the bill kept");
    // Nothing is left unless it is rejected: still a wait, not a no.
    assert_eq!(
        refused(ask(&cafe.waiter, bill, &[(SODA, 1)]).await),
        "other_refund_pending"
    );

    // One that fits beside the other doesn't wait.
    let in_cash = paid(&cafe).await;
    asked(&cafe, in_cash, &[(SODA, 1)]).await;
    asked(&cafe, in_cash, &[(SODA, 1), (BREAD, 1)]).await;
}

#[tokio::test]
async fn v5_a_split_by_lines_is_refunded_part_by_part() {
    let cafe = cafe(130).await;
    let parts = split(&cafe, BillSplit::Lines(vec![vec![1], vec![2]])).await;
    let (sodas, bread) = (parts[0].0, parts[1].0);
    tender(&cafe, sodas, cash(3_000, 3_000)).await;
    assert_eq!(
        refused(ask(&cafe.waiter, bread, &[(BREAD, 1)]).await),
        "bill_not_paid"
    );
    // A paid part is a bill of its own: the other needn't be paid.
    refunded(&cafe, sodas, &[(SODA, 2)]).await;
    assert_eq!(
        refused(ask(&cafe.waiter, sodas, &[(BREAD, 1)]).await),
        "line_not_found"
    );
}

#[tokio::test]
async fn v5_an_equal_splits_parts_are_refunded_together() {
    let cafe = cafe(140).await;
    let parts = split(&cafe, BillSplit::Equal(3)).await;
    for &(part, total) in &parts[..2] {
        tender(&cafe, part, cash(total, total)).await;
    }
    assert_eq!(
        refused(ask(&cafe.waiter, parts[0].0, &[(BREAD, 1)]).await),
        "bill_not_paid",
        "the last guest hasn't paid"
    );
    let (last, total) = parts[2];
    tender(&cafe, last, card(total, None)).await;

    // K25 is more than one part, and comes from the cash of both cash parts.
    let refund = refunded(&cafe, parts[0].0, &[(BREAD, 1)]).await;
    assert_eq!(
        refused(ask(&cafe.waiter, parts[1].0, &[(BREAD, 1)]).await),
        "exceeds_returnable"
    );
    for (part, _) in &parts {
        let shown = read_bill(&cafe, *part).await;
        assert_eq!(shown["lines"], json!([]), "an equal part has no lines");
        assert_eq!(shown["refundable_lines"][1]["refundable_quantity"], 0);
        assert_eq!(shown["refunds"][0]["refund_id"], refund.to_string());
        assert_eq!(shown["refunds"][0]["bill_id"], parts[0].0.to_string());
    }
    let rest = succeeded(ask(&cafe.waiter, last, &[(SODA, 2)]).await);
    assert_eq!(rest["value_minor"], 3_000);
    assert_eq!(rest["amount_minor"], 2 * 1_833 - 2_500);
}

#[tokio::test]
async fn v32_a_bill_paid_by_shares_refunds_only_what_came_in_cash() {
    let cafe = cafe(150).await;
    let pool = pool().await;
    for by_cash in [true, false] {
        let bill = billed(&cafe).await;
        let share = succeeded(
            db::make_bill_share(
                &pool,
                &cafe.waiter,
                key(),
                "req",
                bill,
                ShareRequest::All,
                true,
            )
            .await,
        );
        let share = uuid(&share["share"], "share_id");
        let intent = if by_cash {
            cash(5_500, 5_500)
        } else {
            card(5_500, None)
        };
        succeeded(
            db::pay_bill_share(&pool, &cafe.host, key(), "req", bill, share, intent, true).await,
        );
        if by_cash {
            refunded(&cafe, bill, &[(SODA, 2), (BREAD, 1)]).await;
        } else {
            assert_eq!(
                refused(ask(&cafe.waiter, bill, &[(SODA, 1)]).await),
                "exceeds_cash_paid"
            );
        }
    }
}

#[tokio::test]
async fn pos14_a_refund_names_dishes_the_bill_has_and_a_reason() {
    let cafe = cafe(160).await;
    let bill = paid(&cafe).await;
    let long = "x".repeat(201);
    for (what, reason, code) in [
        (vec![], "cold", "empty_return"),
        (vec![(SODA, 0)], "cold", "quantity_invalid"),
        (vec![(SODA, 1), (SODA, 1)], "cold", "duplicate_line"),
        (vec![(SODA, 1); 201], "cold", "too_many_lines"),
        (vec![(SODA, 1)], "  ", "reason_required"),
        (vec![(SODA, 1)], long.as_str(), "reason_too_long"),
        (vec![(SODA, 1)], "a\u{7}b", "reason_invalid"),
    ] {
        let asked = db::request_bill_refund(
            &pool().await,
            &cafe.waiter,
            key(),
            "req",
            bill,
            dishes(&what),
            reason,
        )
        .await;
        assert!(
            matches!(asked, Err(CommandError::Refused(c)) if c == code),
            "{code}: {asked:?}"
        );
    }
    for (bill, what, code) in [
        (Uuid::now_v7(), (SODA, 1), "bill_not_found"),
        (bill, (9, 1), "line_not_found"),
        (bill, (u16::MAX, 1), "line_not_found"),
        (bill, (SODA, 3), "exceeds_returnable"),
        (billed(&cafe).await, (SODA, 1), "bill_not_paid"),
    ] {
        assert_eq!(refused(ask(&cafe.waiter, bill, &[what]).await), code);
    }
}

#[tokio::test]
async fn pos15_a_refund_is_paid_out_by_who_opened_a_till_that_holds_the_cash() {
    let cafe = cafe(170).await;
    let pool = pool().await;
    let refund = asked(&cafe, paid(&cafe).await, &[(BREAD, 1)]).await;
    decided(&cafe, refund, "approved").await;
    assert_eq!(
        refused(pay_out(&cafe.waiter, refund).await),
        "not_permitted",
        "someone else answers for this drawer"
    );
    assert_eq!(
        refused(pay_out(&cafe.host, Uuid::now_v7()).await),
        "refund_not_found"
    );
    let till = testing::seed_till(&options().await, cafe.org).await;
    let other = at_till(
        &pool,
        &member(cafe.org, 175, "cashier").await,
        cafe.org,
        till,
    )
    .await;
    assert_eq!(refused(pay_out(&other, refund).await), "session_closed");
    succeeded(db::open_till_session(&pool, &other, key(), "req", till, k(2_499)).await);
    assert_eq!(refused(pay_out(&other, refund).await), "insufficient_cash");
    succeeded(pay_out(&cafe.host, refund).await);
}

#[tokio::test]
async fn pos17_cash_up_and_the_days_reports_agree_after_a_refund() {
    let cafe = cafe(180).await;
    let pool = pool().await;
    let rate = TaxRate::parse_percent("16").unwrap();
    succeeded(db::create_tax_rate(&pool, &cafe.owner, key(), "req", rate, None).await);
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    // K55 in cash; K55 with K35 by card; K25 by card. The bread comes back on
    // the first two: K25 in cash, and K20 in cash with the rest outside
    // Scanpay.
    let in_cash = paid(&cafe).await;
    let mixed = paid_partly_by_card(&cafe).await;
    refunded(&cafe, in_cash, &[(BREAD, 1)]).await;
    refunded(&cafe, mixed, &[(BREAD, 1)]).await;
    // Asked for and not yet paid out: no report has it.
    asked(&cafe, in_cash, &[(SODA, 1)]).await;

    let check = async |when: &str| {
        let days = sales(&cafe, None).await;
        for (field, expected) in [
            ("sales_count", 3),
            ("sales_minor", 13_500),
            ("recorded_external_minor", 6_000),
            ("returns_count", 2),
            ("returns_minor", 5_000),
            ("net_sales_minor", 8_500),
            ("returns_tax_minor", 2 * tax::split(2_500, rate).tax_minor),
            ("untaxed_returns_minor", 0),
            ("refunds_count", 2),
            ("refunds_minor", 4_500),
        ] {
            assert_eq!(sum(&days, field), expected, "{when}, {field}: {days:?}");
        }
        let drawer = 10_000 + sum(&days, "sales_minor")
            - sum(&days, "recorded_external_minor")
            - sum(&days, "refunds_minor");
        assert_eq!(expected_cash(&cafe).await, drawer, "{when}");
        let products =
            db::products_report(&pool, &cafe.owner, recent().await, None, None, 50).await;
        let products = products.unwrap().rows;
        let bread = products.iter().find(|p| p["name"] == "Bread").unwrap();
        assert_eq!(bread["quantity_sold"], 3, "{when}");
        assert_eq!(bread["quantity_returned"], 2, "{when}");
        assert_eq!(bread["returns_minor"], 5_000, "{when}");
        let cashiers =
            db::cashiers_report(&pool, &cafe.owner, recent().await, None, None, 50).await;
        let by: BTreeMap<Uuid, Value> = cashiers
            .unwrap()
            .rows
            .into_iter()
            .map(|r| (uuid(&r, "user_id"), r))
            .collect();
        assert_eq!(by.len(), 2, "{when}: {by:?}");
        let (host, manager) = (&by[&cafe.host.user_id()], &by[&cafe.manager]);
        assert_eq!(host["refunds_minor"], 4_500, "who paid it out: {when}");
        assert_eq!(host["returns_count"], 0, "{when}");
        assert_eq!(manager["returns_minor"], 5_000, "who approved it: {when}");
        assert_eq!(manager["refunds_count"], 0, "{when}");
    };
    deliver(cafe.org).await;
    check("counted by the worker").await;

    let today: String =
        sqlx::query_scalar("SELECT (clock_timestamp() AT TIME ZONE 'Africa/Lusaka')::date::text")
            .fetch_one(&mut superuser().await)
            .await
            .unwrap();
    let rebuilt =
        succeeded(db::rebuild_report_totals(&pool, &cafe.owner, key(), "req", &today).await);
    assert_eq!(rebuilt["rebuilt"]["bill_refunds"], 2);
    assert_eq!(rebuilt["rebuilt"]["bills"], 3);
    check("rebuilt").await;
    deliver(cafe.org).await;
    check("the events again").await;

    // The drawer counted to what the reports say closes with nothing missing.
    let session = db::current_till_session(&pool, &cafe.host)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(session.cash_refunds_paid_minor, 4_500);
    let closed = succeeded(
        db::close_till_session(
            &pool,
            &cafe.host,
            key(),
            "req",
            session.till_session_id,
            k(10_000 + 13_500 - 6_000 - 4_500),
        )
        .await,
    );
    assert_eq!(closed["state"], "closed");
    assert_eq!(closed["variance_minor"], 0);
}

#[tokio::test]
async fn u6_a_refund_paid_in_another_branch_keeps_each_branchs_own_figures() {
    let cafe = cafe(190).await;
    let pool = pool().await;
    let bill = paid(&cafe).await;
    // A second branch with a till of its own.
    let branch = Uuid::now_v7();
    let till = testing::seed_till(&options().await, cafe.org).await;
    let mut conn = superuser().await;
    sqlx::query(
        "INSERT INTO shared.branches \
         (id, organization_id, code, name, status, is_default, created_by_user_id, created_at, \
          version) \
         VALUES ($1, $2, 'B02', 'Second', 'active', false, $2, clock_timestamp(), 1)",
    )
    .bind(branch)
    .bind(cafe.org.as_uuid())
    .execute(&mut conn)
    .await
    .unwrap();
    sqlx::query("UPDATE retail.tills SET branch_ref = $1 WHERE id = $2")
        .bind(branch)
        .bind(till)
        .execute(&mut conn)
        .await
        .unwrap();
    let there = at_till(
        &pool,
        &member(cafe.org, 195, "cashier").await,
        cafe.org,
        till,
    )
    .await;
    succeeded(db::open_till_session(&pool, &there, key(), "req", till, k(5_000)).await);

    let refund = uuid(
        &succeeded(ask(&there, bill, &[(BREAD, 1)]).await),
        "refund_id",
    );
    decided(&cafe, refund, "approved").await;
    succeeded(pay_out(&there, refund).await);
    assert_eq!(
        expected_cash(&cafe).await,
        15_500,
        "the first till's cash stays"
    );

    deliver(cafe.org).await;
    let all = sales(&cafe, None).await;
    let paying = sales(&cafe, Some(branch)).await;
    assert_eq!(sum(&all, "returns_minor"), 2_500);
    assert_eq!(sum(&all, "refunds_minor"), 2_500);
    assert_eq!(sum(&paying, "returns_minor"), 0, "the bill's branch has it");
    assert_eq!(sum(&paying, "refunds_minor"), 2_500, "its drawer paid it");
}

#[tokio::test]
async fn pos18_the_bill_refunds_export_has_each_paid_out_dish() {
    let cafe = cafe(200).await;
    let rate = TaxRate::parse_percent("16").unwrap();
    succeeded(db::create_tax_rate(&pool().await, &cafe.owner, key(), "req", rate, None).await);
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    let bill = paid(&cafe).await;
    let refund = refunded(&cafe, bill, &[(BREAD, 1), (SODA, 2)]).await;
    let waiting = paid(&cafe).await;
    asked(&cafe, waiting, &[(SODA, 1)]).await;

    let mut running = RunningExport::start(
        &pool().await,
        &cafe.owner,
        "req-export",
        Export::RestaurantBillRefunds(recent().await),
        None,
        1,
    )
    .await
    .unwrap();
    let mut csv = String::new();
    while let Some(page) = running.next_page().await.unwrap() {
        csv += &page;
    }
    let mut lines = csv.split_terminator("\r\n");
    let header: Vec<&str> = lines.next().unwrap().split(',').collect();
    let rows: Vec<BTreeMap<&str, &str>> = lines
        .map(|line| header.iter().copied().zip(line.split(',')).collect())
        .collect();
    assert_eq!(
        rows.len(),
        2,
        "one row a dish, paid-out refunds only: {csv}"
    );
    let receipt = read_bill(&cafe, bill).await["receipt_number"].clone();
    let tax_part = tax::split(5_500, rate).tax_minor.to_string();
    for (row, line_no, name, quantity, line_amount, amount, value, tax_minor) in [
        (
            &rows[0],
            "1",
            "Soda",
            "2",
            "3000",
            "5500",
            "5500",
            tax_part.as_str(),
        ),
        (&rows[1], "2", "Bread", "1", "2500", "", "", ""),
    ] {
        for (column, expected) in [
            ("refund_id", refund.to_string().as_str()),
            ("bill_id", bill.to_string().as_str()),
            ("receipt_number", receipt.as_str().unwrap()),
            ("requested_by_user_id", &cafe.waiter.user_id().to_string()),
            ("approved_by_user_id", &cafe.manager.to_string()),
            ("paid_by_user_id", &cafe.host.user_id().to_string()),
            ("line_no", line_no),
            ("product_name", name),
            ("quantity", quantity),
            ("line_amount_minor", line_amount),
            ("value_minor", value),
            ("amount_minor", amount),
            ("currency", "ZMW"),
            ("reason", "cold food"),
            ("tax_rate_percent", "16.00"),
            ("tax_minor", tax_minor),
        ] {
            assert_eq!(row[column], expected, "line {line_no}, {column}");
        }
    }
}

#[tokio::test]
async fn r08_another_organization_never_sees_or_refunds_a_bill() {
    let elsewhere = cafe(220).await;
    let cafe = cafe(210).await;
    let bill = paid(&cafe).await;
    assert_eq!(
        refused(ask(&elsewhere.waiter, bill, &[(SODA, 1)]).await),
        "bill_not_found"
    );
    let refund = asked(&cafe, bill, &[(SODA, 1)]).await;
    decided(&cafe, refund, "approved").await;
    assert!(
        db::read_bill_refund(&pool().await, SaleReader::Member(&elsewhere.owner), refund)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        refused(pay_out(&elsewhere.host, refund).await),
        "refund_not_found"
    );
}

#[tokio::test]
async fn pos26_bill_refunds_are_refused_outside_restaurant() {
    let options = options().await;
    let owner = user(230).await;
    let org = testing::seed_organization(&options, owner.user_id, "active").await;
    let till = testing::seed_till(&options, org).await;
    let cashier = at_till(&pool().await, &member(org, 231, "cashier").await, org, till).await;
    assert_eq!(
        refused(ask(&cashier, Uuid::now_v7(), &[(SODA, 1)]).await),
        "product_not_enabled"
    );
    assert_eq!(
        refused(pay_out(&cashier, Uuid::now_v7()).await),
        "product_not_enabled"
    );
    let read = db::read_bill_refund(
        &pool().await,
        SaleReader::Terminal(&cashier),
        Uuid::now_v7(),
    )
    .await;
    assert!(
        matches!(read, Err(CommandError::Refused("product_not_enabled"))),
        "{read:?}"
    );
}
