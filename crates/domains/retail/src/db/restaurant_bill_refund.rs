//! Refunds of a paid Restaurant bill (04 §8.4; V5; POS-14, POS-15; task 47
//! of the project manager's list, 2 Jan 2027: "it works as Retail refunds
//! do"), in three separately audited steps:
//!
//! 1. `request_bill_refund`: at any till of the organization
//!    (`refund.request`), names dishes of a paid bill, how many of each, and
//!    why. The bill never changes (R3). The cash to pay back is what the
//!    dishes cost on the bill, never past the cash it kept less its other
//!    refunds that weren't rejected (the rest is refunded outside Scanpay,
//!    V25). It publishes `bill_refund.requested`; workflow opens a
//!    `bill_refund` approval, and its `approval.decided` reaches
//!    `record_bill_refund_decision`.
//! 2. `record_bill_refund_decision`: authorized or rejected, once.
//! 3. `execute_bill_refund`: the opener of an open till session pays an
//!    authorized refund out, with a `refund_out` movement. Publishes
//!    `bill_refund.executed`.
//!
//! An equal split's parts have no dishes of their own, so they are refunded
//! together: the order's dishes, against the cash all the parts kept, once
//! every part is paid. Stock stays as it is: the dish was made.
//!
//! Lock order (TX-6): the till session; or the order, which every refund of
//! its bills takes, so they are counted in turn.

use scanpay_tx::{
    Audit, Cashier, Command, CommandError, CommandTx, Completed, Decision, Event, Fingerprint,
    ReadTx, SystemCommand, domain::Retail,
};
use scanpay_types::{IdempotencyKey, OrganizationId, Product, new_id};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use super::organization_product::{require_product, require_product_for_read};
use super::restaurant_bill::{bill_json_text, parse, refuse};
use super::restaurant_bill_receipt::{BY_NUMBER, Numbered};
use super::till_session::EXPECTED_CASH;
use super::{DecidedRefund, SaleReader};
use crate::domain::refund::{RefundState, payable_from, return_reason};
use crate::domain::restaurant_bill_refund::{
    RefundedDish, bill_refund_amount, check_refunded_dishes, dish_refund_value,
};

/// Owner, Manager and Cashier ask for a refund at a till.
const REQUEST_REFUND: &str = "refund.request";
/// Paying out is operating the till.
const OPERATE: &str = "till.operate";
const READ: &str = "sale.read";

/// One refund as the API shows it, from the row `f`.
macro_rules! bill_refund_json {
    () => {
        "json_build_object( \
           'refund_id', f.id, \
           'bill_id', f.bill_id, \
           'currency', f.currency, \
           'value_minor', f.value_minor, \
           'amount_minor', f.amount_minor, \
           'reason', f.reason, \
           'state', f.state, \
           'lines', (SELECT json_agg(json_build_object( \
                       'line_no', fl.line_no, \
                       'product_id', fl.product_ref, \
                       'product_name', fl.product_name, \
                       'unit_price_minor', fl.unit_price_minor, \
                       'quantity', fl.quantity, \
                       'amount_minor', fl.amount_minor) ORDER BY fl.line_no) \
                     FROM retail.restaurant_bill_refund_lines fl \
                     WHERE fl.organization_id = f.organization_id AND fl.refund_id = f.id), \
           'requested_by_user_id', f.requested_by_user_id, \
           'requested_at', to_char(f.requested_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'), \
           'approval_id', f.approval_ref, \
           'decided_by_user_id', f.decided_by_user_id, \
           'decided_at', to_char(f.decided_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'), \
           'executed_by_user_id', f.executed_by_user_id, \
           'executed_at', to_char(f.executed_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'), \
           'till_session_id', f.till_session_id)"
    };
}
pub(super) use bill_refund_json;

const SHOWN: &str = concat!(
    "SELECT ",
    bill_refund_json!(),
    "::text FROM retail.restaurant_bill_refunds f WHERE f.id = $1"
);

/// The order of bill `$2`, if the bill is the organization's (`$1`).
const ORDER_OF: &str = "SELECT order_id FROM retail.restaurant_bills \
     WHERE organization_id = $1 AND id = $2";

/// Of bill `$2` and those refunded together with it: whether all are paid,
/// the cash their tenders kept, the cash their refunds that weren't rejected
/// already take, and how much of that still waits for a decision.
const CASH_OF: &str = "SELECT bool_and(b.status = 'paid'), \
       coalesce(sum((SELECT sum(t.amount_minor) FROM retail.restaurant_bill_tenders t \
                      WHERE t.organization_id = b.organization_id AND t.bill_id = b.id \
                        AND t.origin = 'cash')), 0)::bigint, \
       coalesce(sum((SELECT sum(r.amount_minor) FROM retail.restaurant_bill_refunds r \
                      WHERE r.organization_id = b.organization_id AND r.bill_id = b.id \
                        AND r.state <> 'rejected')), 0)::bigint, \
       coalesce(sum((SELECT sum(r.amount_minor) FROM retail.restaurant_bill_refunds r \
                      WHERE r.organization_id = b.organization_id AND r.bill_id = b.id \
                        AND r.state = 'requested')), 0)::bigint, \
       min(b.currency::text) \
     FROM retail.restaurant_bills_refunded_together($1, $2) g \
     JOIN retail.restaurant_bills b ON b.organization_id = $1 AND b.id = g.bill_id";

/// The dishes of bill `$2`, each with how many of it the refunds that
/// weren't rejected already hold.
const DISHES_OF: &str = "SELECT d.line_no, d.product_ref, d.product_name, d.unit_price_minor, \
            d.quantity::bigint, coalesce(x.refunded, 0)::bigint \
     FROM retail.restaurant_bill_dishes($1, $2) d \
     LEFT JOIN (SELECT l.line_no, sum(l.quantity) AS refunded \
                  FROM retail.restaurant_bills_refunded_together($1, $2) g \
                  JOIN retail.restaurant_bill_refunds r \
                    ON r.organization_id = $1 AND r.bill_id = g.bill_id \
                  JOIN retail.restaurant_bill_refund_lines l \
                    ON l.organization_id = r.organization_id AND l.refund_id = r.id \
                 WHERE r.state <> 'rejected' GROUP BY l.line_no) x ON x.line_no = d.line_no";

fn refund_state(text: &str) -> Result<RefundState, sqlx::Error> {
    RefundState::parse(text).ok_or_else(|| sqlx::Error::Protocol("unknown refund state".into()))
}

async fn shown(tx: &mut CommandTx<Retail>, refund: Uuid) -> Result<Value, sqlx::Error> {
    let text: String = tx
        .fetch_scalar(sqlx::query_scalar(SHOWN).bind(refund))
        .await?;
    parse(&text)
}

/// A dish of the bill: line, product, name, unit price, billed, refunded.
type Dish = (i16, Uuid, String, i64, i64, i64);

/// `request_bill_refund`: at a till terminal, permission `refund.request`,
/// sensitive. Refused before anything is stored: `empty_return`,
/// `too_many_lines`, `quantity_invalid`, `duplicate_line`, `reason_required`,
/// `reason_too_long`, `reason_invalid`. Refusals stored:
/// `product_not_enabled`, `bill_not_found` (also another organization's),
/// `bill_not_paid` (or another part of its equal split isn't),
/// `line_not_found`, `exceeds_returnable` (more of a dish than was billed,
/// with the refunds that weren't rejected), `other_refund_pending` (a refund
/// that isn't decided yet holds cash this one needs), `exceeds_cash_paid` (no
/// cash of the bill left to give back).
pub async fn request_bill_refund(
    pool: &PgPool,
    cashier: &Cashier,
    key: IdempotencyKey,
    correlation_id: &str,
    bill_id: Uuid,
    dishes: Vec<RefundedDish>,
    reason: &str,
) -> Result<Completed, CommandError> {
    check_refunded_dishes(&dishes).map_err(|e| CommandError::Refused(e.code()))?;
    let reason = return_reason(reason).map_err(|e| CommandError::Refused(e.code()))?;
    let mut canonical = format!("{bill_id}\n{reason}");
    for dish in &dishes {
        canonical.push_str(&format!("\n{}:{}", dish.line_no, dish.quantity));
    }
    let command = Command::new(
        "request_bill_refund",
        key,
        Fingerprint::new(1, canonical.as_bytes()),
        correlation_id,
    )
    .sensitive()
    .target("restaurant_bill", bill_id);
    let (user_id, device, cashier_session) = (
        cashier.user_id(),
        cashier.device_id(),
        cashier.cashier_session_id(),
    );
    CommandTx::run_pos(
        pool,
        cashier,
        REQUEST_REFUND,
        command,
        move |tx: &mut CommandTx<Retail>| {
            let (dishes, reason) = (dishes.clone(), reason.clone());
            Box::pin(async move {
                if let Some(refusal) = require_product(tx, Product::Restaurant).await? {
                    return Ok(refusal);
                }
                let organization = tx.organization_id().as_uuid();
                let found: Option<(Uuid,)> = tx
                    .fetch_optional(sqlx::query_as(ORDER_OF).bind(organization).bind(bill_id))
                    .await?;
                let Some((order_id,)) = found else {
                    return refuse("bill_not_found");
                };
                tx.execute(
                    sqlx::query("SELECT 1 FROM retail.restaurant_orders WHERE id = $1 FOR UPDATE")
                        .bind(order_id),
                )
                .await?;
                let (paid, kept, taken, undecided, currency): (bool, i64, i64, i64, String) = tx
                    .fetch_optional(sqlx::query_as(CASH_OF).bind(organization).bind(bill_id))
                    .await?
                    .ok_or(sqlx::Error::RowNotFound)?;
                if !paid {
                    return refuse("bill_not_paid");
                }
                let billed: Vec<Dish> = tx
                    .fetch_all(sqlx::query_as(DISHES_OF).bind(organization).bind(bill_id))
                    .await?;
                let mut value: i64 = 0;
                let mut priced = Vec::with_capacity(dishes.len());
                for dish in &dishes {
                    let Some((line_no, product, name, price, quantity, refunded)) = billed
                        .iter()
                        .find(|b| u16::try_from(b.0) == Ok(dish.line_no))
                    else {
                        return refuse("line_not_found");
                    };
                    let worth = match dish_refund_value(*price, *quantity, *refunded, dish.quantity)
                    {
                        Ok(worth) => worth,
                        Err(e) => return refuse(e.code()),
                    };
                    value = value
                        .checked_add(worth)
                        .ok_or_else(|| sqlx::Error::Protocol("a refund overflows".into()))?;
                    priced.push((*line_no, *product, name, *price, dish.quantity, worth));
                }
                let amount = match bill_refund_amount(value, kept, taken, undecided) {
                    Ok(amount) => amount,
                    Err(e) => return refuse(e.code()),
                };
                let refund_id = new_id();
                tx.execute(
                    sqlx::query(
                        "INSERT INTO retail.restaurant_bill_refunds (id, organization_id, \
                           bill_id, currency, value_minor, amount_minor, reason, \
                           requested_by_user_id, device_ref, cashier_session_ref, state, \
                           requested_at, version) \
                         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, 'requested', \
                           clock_timestamp(), 1)",
                    )
                    .bind(refund_id)
                    .bind(organization)
                    .bind(bill_id)
                    .bind(&currency)
                    .bind(value)
                    .bind(amount)
                    .bind(&reason)
                    .bind(user_id)
                    .bind(device)
                    .bind(cashier_session),
                )
                .await?;
                for (line_no, product, name, price, quantity, worth) in priced {
                    let quantity = i32::try_from(quantity)
                        .map_err(|_| sqlx::Error::Protocol("a checked quantity".into()))?;
                    tx.execute(
                        sqlx::query(
                            "INSERT INTO retail.restaurant_bill_refund_lines (organization_id, \
                               refund_id, line_no, product_ref, product_name, unit_price_minor, \
                               quantity, amount_minor) \
                             VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
                        )
                        .bind(organization)
                        .bind(refund_id)
                        .bind(line_no)
                        .bind(product)
                        .bind(name)
                        .bind(price)
                        .bind(quantity)
                        .bind(worth),
                    )
                    .await?;
                }
                Ok(Decision::Commit {
                    result: shown(tx, refund_id).await?,
                    audit: Audit::new("request_bill_refund", "restaurant_bill_refund", refund_id),
                    events: vec![Event::new(
                        "bill_refund.requested",
                        1,
                        "restaurant_bill_refund",
                        refund_id,
                        1,
                        json!({
                            "refund_id": refund_id,
                            "bill_id": bill_id,
                            "currency": currency,
                            "amount_minor": amount,
                            "requested_by_user_id": user_id,
                        }),
                    )],
                })
            })
        },
    )
    .await
}

/// `record_bill_refund_decision`: a system command keyed by the
/// `approval.decided` event's id (R4: the approval authorizes this one
/// refund, and retail rechecks it). A requested refund becomes authorized or
/// rejected; a rejected one frees its dishes and its cash. Stored refusals:
/// `refund_not_found`, `refund_not_requested`.
pub async fn record_bill_refund_decision(
    pool: &PgPool,
    organization_id: OrganizationId,
    event_id: Uuid,
    correlation_id: &str,
    decided: DecidedRefund,
) -> Result<Completed, CommandError> {
    let mut canonical = decided.approval_id.as_bytes().to_vec();
    canonical.extend_from_slice(decided.refund_id.as_bytes());
    canonical.push(u8::from(decided.approved));
    canonical.extend_from_slice(decided.approver_user_id.as_bytes());
    let command = SystemCommand::new(
        "record_bill_refund_decision",
        event_id,
        Fingerprint::new(1, &canonical),
        correlation_id,
    );
    CommandTx::run_system(
        pool,
        organization_id,
        command,
        move |tx: &mut CommandTx<Retail>| {
            Box::pin(async move {
                let found: Option<(String,)> = tx
                    .fetch_optional(
                        sqlx::query_as(
                            "SELECT state FROM retail.restaurant_bill_refunds \
                             WHERE id = $1 FOR UPDATE",
                        )
                        .bind(decided.refund_id),
                    )
                    .await?;
                let Some((state,)) = found else {
                    return refuse("refund_not_found");
                };
                let next = match refund_state(&state)?.decide(decided.approved) {
                    Ok(next) => next,
                    Err(e) => return refuse(e.code()),
                };
                tx.execute(
                    sqlx::query(
                        "UPDATE retail.restaurant_bill_refunds SET state = $2, \
                         approval_ref = $3, decided_by_user_id = $4, \
                         decided_at = clock_timestamp(), version = version + 1 WHERE id = $1",
                    )
                    .bind(decided.refund_id)
                    .bind(next.as_str())
                    .bind(decided.approval_id)
                    .bind(decided.approver_user_id),
                )
                .await?;
                Ok(Decision::Commit {
                    result: json!({
                        "refund_id": decided.refund_id,
                        "state": next.as_str(),
                        "approval_id": decided.approval_id,
                    }),
                    audit: Audit::new(
                        "record_bill_refund_decision",
                        "restaurant_bill_refund",
                        decided.refund_id,
                    ),
                    events: vec![],
                })
            })
        },
    )
    .await
}

/// `execute_bill_refund`: at a till terminal, permission `till.operate`,
/// sensitive, by the opener of the till's open session. Refusals stored:
/// `product_not_enabled`, `refund_not_found` (also another organization's),
/// `refund_not_authorized` (requested, rejected or already paid out),
/// `session_closed`, `not_permitted` (someone else opened the session),
/// `insufficient_cash`. Records a `refund_out` movement of the refund's
/// amount in that session. Publishes `bill_refund.executed`.
pub async fn execute_bill_refund(
    pool: &PgPool,
    cashier: &Cashier,
    key: IdempotencyKey,
    correlation_id: &str,
    refund_id: Uuid,
) -> Result<Completed, CommandError> {
    let command = Command::new(
        "execute_bill_refund",
        key,
        Fingerprint::new(1, refund_id.as_bytes()),
        correlation_id,
    )
    .sensitive()
    .target("restaurant_bill_refund", refund_id);
    let (device_till, user_id) = (cashier.till_id(), cashier.user_id());
    CommandTx::run_pos(
        pool,
        cashier,
        OPERATE,
        command,
        move |tx: &mut CommandTx<Retail>| {
            Box::pin(async move {
                if let Some(refusal) = require_product(tx, Product::Restaurant).await? {
                    return Ok(refusal);
                }
                let session: Option<(Uuid, Uuid)> = tx
                    .fetch_optional(
                        sqlx::query_as(
                            "SELECT id, opened_by_user_id FROM retail.till_sessions \
                             WHERE till_id = $1 AND state = 'open' FOR UPDATE",
                        )
                        .bind(device_till),
                    )
                    .await?;
                let found: Option<(Uuid, String, i64, String, i32)> = tx
                    .fetch_optional(
                        sqlx::query_as(
                            "SELECT bill_id, state, amount_minor, currency::text, version \
                             FROM retail.restaurant_bill_refunds WHERE id = $1 FOR UPDATE",
                        )
                        .bind(refund_id),
                    )
                    .await?;
                let Some((bill_id, state, amount, currency, version)) = found else {
                    return refuse("refund_not_found");
                };
                if let Err(e) = refund_state(&state)?.execute() {
                    return refuse(e.code());
                }
                let Some((session_id, opener)) = session else {
                    return refuse("session_closed");
                };
                if opener != user_id {
                    return refuse("not_permitted");
                }
                let expected: i64 = tx
                    .fetch_scalar(sqlx::query_scalar(EXPECTED_CASH).bind(session_id))
                    .await?;
                if let Err(e) = payable_from(expected, amount) {
                    return refuse(e.code());
                }
                tx.execute(
                    sqlx::query(
                        "INSERT INTO retail.cash_movements (id, organization_id, \
                           till_session_id, kind, amount_minor, source_ref, occurred_at) \
                         VALUES ($1, $2, $3, 'refund_out', $4, $5, clock_timestamp())",
                    )
                    .bind(new_id())
                    .bind(tx.organization_id().as_uuid())
                    .bind(session_id)
                    .bind(amount)
                    .bind(refund_id),
                )
                .await?;
                tx.execute(
                    sqlx::query(
                        "UPDATE retail.restaurant_bill_refunds SET state = 'executed', \
                         executed_by_user_id = $2, executed_at = clock_timestamp(), \
                         till_session_id = $3, version = version + 1 WHERE id = $1",
                    )
                    .bind(refund_id)
                    .bind(user_id)
                    .bind(session_id),
                )
                .await?;
                Ok(Decision::Commit {
                    result: shown(tx, refund_id).await?,
                    audit: Audit::new("execute_bill_refund", "restaurant_bill_refund", refund_id),
                    events: vec![Event::new(
                        "bill_refund.executed",
                        1,
                        "restaurant_bill_refund",
                        refund_id,
                        i64::from(version) + 1,
                        json!({
                            "refund_id": refund_id,
                            "bill_id": bill_id,
                            "till_session_id": session_id,
                            "currency": currency,
                            "amount_minor": amount,
                        }),
                    )],
                })
            })
        },
    )
    .await
}

/// A bill refund of the session organization, as [`request_bill_refund`]
/// returns it: a member needs `sale.read`; a terminal needs
/// `refund.request`. Refused `product_not_enabled` outside Restaurant.
pub async fn read_bill_refund(
    pool: &PgPool,
    reader: SaleReader<'_>,
    refund_id: Uuid,
) -> Result<Option<Value>, CommandError> {
    let mut tx = match reader {
        SaleReader::Member(signed_in) => {
            ReadTx::<Retail>::begin_member(pool, signed_in, Some(READ)).await?
        }
        SaleReader::Terminal(cashier) => {
            ReadTx::<Retail>::begin_pos(pool, cashier, Some(REQUEST_REFUND)).await?
        }
    };
    require_product_for_read(&mut tx, Product::Restaurant).await?;
    let text: Option<(String,)> = tx
        .fetch_optional(sqlx::query_as(SHOWN).bind(refund_id))
        .await?;
    tx.finish().await?;
    text.map(|(text,)| parse(&text))
        .transpose()
        .map_err(CommandError::Database)
}

/// What a refund can name of the paid bill whose receipt, or one of whose
/// shares' receipts, is numbered `number`: the bill's id and currency, and its
/// dishes with how many of each can still go back. At a till terminal with
/// `refund.request`, for any till's bill, since any till refunds it: a
/// colleague's bill otherwise stays unread (`sale.read_own`), so nothing else
/// of it is shown. `None` if the organization has no such receipt. Refused
/// `product_not_enabled` outside Restaurant, and `bill_not_paid` while the
/// bill, or another part of its equal split, isn't paid.
pub async fn read_refundable_bill(
    pool: &PgPool,
    cashier: &Cashier,
    number: &str,
) -> Result<Option<Value>, CommandError> {
    let mut tx = ReadTx::<Retail>::begin_pos(pool, cashier, Some(REQUEST_REFUND)).await?;
    require_product_for_read(&mut tx, Product::Restaurant).await?;
    let found: Option<Numbered> = tx
        .fetch_optional(sqlx::query_as(BY_NUMBER).bind(number))
        .await?;
    let Some(Numbered { bill, .. }) = found else {
        tx.finish().await?;
        return Ok(None);
    };
    let (paid, ..): (bool, i64, i64, i64, String) = tx
        .fetch_optional(
            sqlx::query_as(CASH_OF)
                .bind(cashier.organization_id().as_uuid())
                .bind(bill),
        )
        .await?
        .ok_or(sqlx::Error::RowNotFound)?;
    if !paid {
        tx.finish().await?;
        return Err(CommandError::Refused("bill_not_paid"));
    }
    let text: String = tx
        .fetch_scalar(sqlx::query_scalar(bill_json_text()).bind(bill))
        .await?;
    tx.finish().await?;
    let shown = parse(&text).map_err(CommandError::Database)?;
    Ok(Some(json!({
        "bill_id": shown["bill_id"],
        "receipt_number": number,
        "currency": shown["currency"],
        "refundable_lines": shown["refundable_lines"],
    })))
}
