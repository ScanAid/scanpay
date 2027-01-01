//! Returns and cash refunds (Phase 2; POS-14, POS-15; decided by Mwapsam
//! 19 Dec 2026): three separately audited steps.
//!
//! 1. `record_return`: an Owner or Manager (`return.authorize`) records the
//!    lines and quantities of a completed sale coming back; the return is
//!    authorized as it is recorded and never creates a refund.
//! 2. `request_cash_refund`: at a till terminal (`refund.request`), a refund
//!    against one return, never above what the return is worth less its
//!    other refunds that weren't rejected. It publishes
//!    `cash_refund.requested`; workflow opens the approval, and its
//!    `approval.decided` reaches `record_refund_decision`.
//! 3. `execute_cash_refund`: the opener of the till's open session pays an
//!    authorized refund out, once, with a `refund_out` cash movement.
//!
//! Lock order, as sales (retail's TX-6): till session, then sale or refund.
//! Recording a return and requesting a refund lock the sale `FOR UPDATE`,
//! so two of them for one sale run one after the other and each sees the
//! other's quantities and amounts.

use scanpay_tx::{
    Audit, Cashier, Command, CommandError, CommandTx, Completed, Decision, Event, Fingerprint,
    ReadTx, SignedIn, SystemCommand, Terminal, domain::Retail,
};
use scanpay_types::{IdempotencyKey, Money, OrganizationId, new_id};
use serde_json::{Value, json};
use sqlx::PgPool;

use super::organization_product::require_product;
use scanpay_types::Product;
use uuid::Uuid;

use crate::db::{SaleReader, stock::put_back_returned, till_session::EXPECTED_CASH};
use crate::domain::refund::{
    RefundState, ReturnLine, cash_refundable, check_return_lines, payable_from, refund_amount,
    refundable, return_reason, returnable,
};
use crate::domain::sale::SaleState;

/// DEC-31 (extended 19 Dec 2026): Owner and Manager record returns.
const AUTHORIZE_RETURN: &str = "return.authorize";
/// Owner, Manager and Cashier ask for a cash refund at a till.
const REQUEST_REFUND: &str = "refund.request";
/// Paying out is operating the till.
const OPERATE: &str = "till.operate";
const READ: &str = "sale.read";

/// The cash given back on the sale `s`: its refunds that were paid out. One
/// that is only approved is left out (R4).
macro_rules! refunded_minor {
    () => {
        "(SELECT coalesce(sum(cr.amount_minor), 0)::bigint \
          FROM retail.returns rt \
          JOIN retail.cash_refunds cr \
            ON cr.organization_id = rt.organization_id AND cr.return_id = rt.id \
          WHERE rt.organization_id = s.organization_id AND rt.sale_id = s.id \
            AND cr.state = 'executed')"
    };
}
pub(super) use refunded_minor;

macro_rules! return_json {
    () => {
        "SELECT json_build_object( \
           'return_id', r.id, \
           'sale_id', r.sale_id, \
           'currency', r.currency, \
           'amount_minor', r.amount_minor, \
           'reason', r.reason, \
           'authorized_by_user_id', r.authorized_by_user_id, \
           'authorized_at', to_char(r.authorized_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'), \
           'lines', (SELECT json_agg(json_build_object( \
                       'line_no', l.line_no, 'quantity', l.quantity, \
                       'amount_minor', l.amount_minor, 'restock', l.restock) ORDER BY l.line_no) \
                     FROM retail.return_lines l \
                     WHERE l.organization_id = r.organization_id AND l.return_id = r.id) \
         )::text \
         FROM retail.returns r WHERE r.id = $1"
    };
}

macro_rules! refund_json {
    () => {
        "SELECT json_build_object( \
           'refund_id', c.id, \
           'return_id', c.return_id, \
           'currency', c.currency, \
           'amount_minor', c.amount_minor, \
           'state', c.state, \
           'requested_by_user_id', c.requested_by_user_id, \
           'requested_at', to_char(c.requested_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'), \
           'approval_id', c.approval_ref, \
           'decided_at', to_char(c.decided_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'), \
           'executed_by_user_id', c.executed_by_user_id, \
           'executed_at', to_char(c.executed_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'), \
           'till_session_id', c.till_session_id \
         )::text \
         FROM retail.cash_refunds c WHERE c.id = $1"
    };
}

fn parse(text: &str) -> Result<Value, sqlx::Error> {
    serde_json::from_str(text).map_err(|e| sqlx::Error::Decode(Box::new(e)))
}

async fn json_of(
    tx: &mut CommandTx<Retail>,
    query: &'static str,
    id: Uuid,
) -> Result<Value, sqlx::Error> {
    let text: String = tx.fetch_scalar(sqlx::query_scalar(query).bind(id)).await?;
    parse(&text)
}

fn refuse(code: &'static str) -> Result<Decision, sqlx::Error> {
    Ok(Decision::Refuse { code })
}

fn sale_state(text: &str) -> Result<SaleState, sqlx::Error> {
    match text {
        "open" => Ok(SaleState::Open),
        "completed" => Ok(SaleState::Completed),
        "voided" => Ok(SaleState::Voided),
        _ => Err(sqlx::Error::Protocol("unknown sale state".into())),
    }
}

fn refund_state(text: &str) -> Result<RefundState, sqlx::Error> {
    RefundState::parse(text).ok_or_else(|| sqlx::Error::Protocol("unknown refund state".into()))
}

/// `record_return` (POS-14): permission `return.authorize`, sensitive.
/// Refused before the transaction, not stored: `empty_return`,
/// `too_many_lines`, `quantity_invalid`, `duplicate_line`,
/// `reason_required`, `reason_too_long`, `reason_invalid`. Stored refusals:
/// `sale_not_found` (also another organization's), `sale_not_completed`,
/// `line_not_found`, `exceeds_returnable` (counting earlier returns, with
/// the sale locked). Each line is valued at the price sold; a line marked
/// `restock` goes back in stock only if the product is tracked when the return
/// is recorded, and the line's stored `restock` says whether it did (POS-13).
/// Publishes `return.authorized`.
pub async fn record_return(
    pool: &PgPool,
    signed_in: &SignedIn,
    key: IdempotencyKey,
    correlation_id: &str,
    sale_id: Uuid,
    lines: &[ReturnLine],
    reason: &str,
) -> Result<Completed, CommandError> {
    let (command, reason) = return_command(key, correlation_id, sale_id, lines, reason, None)?;
    let lines = lines.to_vec();
    CommandTx::run_member(
        pool,
        signed_in,
        AUTHORIZE_RETURN,
        command,
        move |tx: &mut CommandTx<Retail>| {
            Box::pin(record(tx, sale_id, lines.clone(), reason.clone()))
        },
    )
    .await
}

/// `record_return` at a till (slice 2; ADR-018): the member whose PIN shared
/// checked at the till where a cashier is signed in authorizes the return,
/// exactly as with their own token, while that cashier session is live;
/// audited with the till's cashier session and device.
pub async fn record_return_at_till(
    pool: &PgPool,
    at_till: &Terminal,
    key: IdempotencyKey,
    correlation_id: &str,
    sale_id: Uuid,
    lines: &[ReturnLine],
    reason: &str,
) -> Result<Completed, CommandError> {
    let (command, reason) = return_command(
        key,
        correlation_id,
        sale_id,
        lines,
        reason,
        Some(at_till.user_id()),
    )?;
    let lines = lines.to_vec();
    CommandTx::run_terminal(
        pool,
        at_till,
        AUTHORIZE_RETURN,
        command,
        move |tx: &mut CommandTx<Retail>| {
            Box::pin(record(tx, sale_id, lines.clone(), reason.clone()))
        },
    )
    .await
}

/// The checks before the transaction and the command, with its checked
/// reason. At a till, the authorizing member is part of the request, so
/// another member's PIN with the same key is a different request.
fn return_command(
    key: IdempotencyKey,
    correlation_id: &str,
    sale_id: Uuid,
    lines: &[ReturnLine],
    reason: &str,
    at_till_by: Option<Uuid>,
) -> Result<(Command, String), CommandError> {
    check_return_lines(lines).map_err(|e| CommandError::Refused(e.code()))?;
    let reason = return_reason(reason).map_err(|e| CommandError::Refused(e.code()))?;
    let mut canonical = format!("{sale_id}\n{reason}");
    for line in lines {
        canonical.push_str(&format!("\n{}:{}", line.line_no, line.quantity));
        // Only when asked for, so a key stored before restocking existed
        // still matches its request.
        if line.restock {
            canonical.push_str(":restock");
        }
    }
    if let Some(member) = at_till_by {
        canonical.push_str(&format!("\nby:{member}"));
    }
    let command = Command::new(
        "record_return",
        key,
        Fingerprint::new(1, canonical.as_bytes()),
        correlation_id,
    )
    .sensitive();
    Ok((command, reason))
}

/// The return itself, authorized by the member the command runs for.
async fn record(
    tx: &mut CommandTx<Retail>,
    sale_id: Uuid,
    lines: Vec<ReturnLine>,
    reason: String,
) -> Result<Decision, sqlx::Error> {
    let user_id = tx
        .user_id()
        .ok_or_else(|| sqlx::Error::Protocol("a return is authorized by a member".into()))?;
    // Retail's lifecycle only (POS-26).
    if let Some(refusal) = require_product(tx, Product::Retail).await? {
        return Ok(refusal);
    }
    let sale: Option<(String, String)> = tx
        .fetch_optional(
            sqlx::query_as(
                "SELECT state, currency::text FROM retail.pos_sales \
                 WHERE id = $1 FOR UPDATE",
            )
            .bind(sale_id),
        )
        .await?;
    let Some((state, currency)) = sale else {
        return refuse("sale_not_found");
    };
    let state = sale_state(&state)?;
    if state != SaleState::Completed {
        return refuse("sale_not_completed");
    }
    let mut priced = Vec::with_capacity(lines.len());
    let mut amount: i64 = 0;
    for line in &lines {
        let sold: Option<(i32, i64, i64)> = tx
            .fetch_optional(
                sqlx::query_as(
                    "SELECT l.quantity, l.unit_price_minor, \
                            (SELECT coalesce(sum(r.quantity), 0)::bigint \
                             FROM retail.return_lines r \
                             WHERE r.organization_id = l.organization_id \
                               AND r.sale_id = l.sale_id AND r.line_no = l.line_no) \
                     FROM retail.sale_lines l WHERE l.sale_id = $1 AND l.line_no = $2",
                )
                .bind(sale_id)
                .bind(i16::try_from(line.line_no).unwrap_or(i16::MAX)),
            )
            .await?;
        let Some((sold, unit_price, returned)) = sold else {
            return refuse("line_not_found");
        };
        let sold = u32::try_from(sold).unwrap_or(0);
        let returned = u32::try_from(returned).unwrap_or(u32::MAX);
        if let Err(e) = returnable(state, sold, returned, line.quantity) {
            return refuse(e.code());
        }
        let line_amount = unit_price
            .checked_mul(i64::from(line.quantity))
            .ok_or_else(|| sqlx::Error::Protocol("return line overflow".into()))?;
        amount = amount
            .checked_add(line_amount)
            .ok_or_else(|| sqlx::Error::Protocol("return overflow".into()))?;
        priced.push((line, line_amount));
    }

    let return_id = new_id();
    let organization = tx.organization_id().as_uuid();
    tx.execute(
        sqlx::query(
            "INSERT INTO retail.returns (id, organization_id, sale_id, currency, \
               amount_minor, reason, authorized_by_user_id, authorized_at) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, clock_timestamp())",
        )
        .bind(return_id)
        .bind(organization)
        .bind(sale_id)
        .bind(&currency)
        .bind(amount)
        .bind(&reason)
        .bind(user_id),
    )
    .await?;
    // Goods go back to the branch that sold them (Mwapsam, 1 Jan 2027).
    let branch: Uuid = tx
        .fetch_scalar(
            sqlx::query_scalar(
                "SELECT t.branch_ref FROM retail.pos_sales s \
                 JOIN retail.till_sessions t \
                   ON t.organization_id = s.organization_id AND t.id = s.till_session_id \
                 WHERE s.id = $1",
            )
            .bind(sale_id),
        )
        .await?;
    if lines.iter().any(|l| l.restock) {
        // What goes back is decided and done under the same locks,
        // so tracking can't stop in between. After the sale's own
        // lock and by product id, as everywhere (db/stock.rs).
        let wanted: Vec<i16> = lines
            .iter()
            .map(|l| i16::try_from(l.line_no).unwrap_or(i16::MAX))
            .collect();
        let _: Vec<(Uuid,)> = tx
            .fetch_all(
                sqlx::query_as(
                    "SELECT s.product_id FROM retail.stock_levels s \
                     WHERE s.tracked AND s.branch_ref = $3 AND s.product_id IN \
                       (SELECT product_ref FROM retail.sale_lines \
                        WHERE sale_id = $1 AND line_no = ANY($2)) \
                     ORDER BY s.product_id FOR UPDATE",
                )
                .bind(sale_id)
                .bind(&wanted)
                .bind(branch),
            )
            .await?;
    }
    for (line, line_amount) in priced {
        // `restock` is stored as what happens, not as asked: the
        // goods go back only if the product is tracked now. When
        // the sale ran doesn't matter: a count taken since it was
        // taken while the customer had them, so goods back on the
        // shelf add to it (POS-13).
        tx.execute(
            sqlx::query(
                "INSERT INTO retail.return_lines (organization_id, return_id, \
                   sale_id, line_no, quantity, amount_minor, restock) \
                 SELECT $1, $2, $3, $4, $5, $6, \
                        $7 AND EXISTS ( \
                          SELECT 1 FROM retail.sale_lines sl \
                          JOIN retail.stock_levels lv \
                            ON lv.organization_id = sl.organization_id \
                           AND lv.product_id = sl.product_ref AND lv.tracked \
                           AND lv.branch_ref = $8 \
                          WHERE sl.sale_id = $3 AND sl.line_no = $4)",
            )
            .bind(organization)
            .bind(return_id)
            .bind(sale_id)
            .bind(i16::try_from(line.line_no).unwrap_or(i16::MAX))
            .bind(i32::try_from(line.quantity).unwrap_or(i32::MAX))
            .bind(line_amount)
            .bind(line.restock)
            .bind(branch),
        )
        .await?;
    }
    put_back_returned(tx, return_id, branch, user_id).await?;
    Ok(Decision::Commit {
        result: json_of(tx, return_json!(), return_id).await?,
        audit: Audit::new("record_return", "return", return_id),
        events: vec![Event::new(
            "return.authorized",
            1,
            "return",
            return_id,
            1,
            json!({
                "return_id": return_id,
                "sale_id": sale_id,
                "currency": currency,
                "amount_minor": amount,
            }),
        )],
    })
}

/// `request_cash_refund` (POS-15): at a till terminal, permission
/// `refund.request`, sensitive. Refused before the transaction, not stored:
/// `amount_invalid` (zero). Stored refusals: `return_not_found` (also
/// another organization's), `currency_mismatch`, `exceeds_refundable`
/// (with the sale locked; a requested, authorized or executed refund takes
/// its amount, a rejected one doesn't) and `exceeds_cash_paid` (V25: all
/// the sale's cash refunds together stay within the cash its tenders kept). Publishes `cash_refund.requested`,
/// which asks workflow for an approval (DEC-37's safe default: every refund
/// is approved).
pub async fn request_cash_refund(
    pool: &PgPool,
    cashier: &Cashier,
    key: IdempotencyKey,
    correlation_id: &str,
    return_id: Uuid,
    amount: Money,
) -> Result<Completed, CommandError> {
    refund_amount(amount.amount_minor()).map_err(|e| CommandError::Refused(e.code()))?;
    let canonical = format!(
        "{return_id}\n{}\n{}",
        amount.currency(),
        amount.amount_minor()
    );
    let command = Command::new(
        "request_cash_refund",
        key,
        Fingerprint::new(1, canonical.as_bytes()),
        correlation_id,
    )
    .sensitive();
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
            Box::pin(async move {
                // Retail's lifecycle only (POS-26).
                if let Some(refusal) = require_product(tx, Product::Retail).await? {
                    return Ok(refusal);
                }
                let found: Option<(Uuid, i64, String)> = tx
                    .fetch_optional(
                        sqlx::query_as(
                            "SELECT sale_id, amount_minor, currency::text FROM retail.returns \
                             WHERE id = $1",
                        )
                        .bind(return_id),
                    )
                    .await?;
                let Some((sale_id, worth, currency)) = found else {
                    return refuse("return_not_found");
                };
                tx.execute(
                    sqlx::query("SELECT 1 FROM retail.pos_sales WHERE id = $1 FOR UPDATE")
                        .bind(sale_id),
                )
                .await?;
                if currency != amount.currency().as_str() {
                    return refuse("currency_mismatch");
                }
                let taken: i64 = tx
                    .fetch_scalar(
                        sqlx::query_scalar(
                            "SELECT coalesce(sum(amount_minor), 0)::bigint \
                             FROM retail.cash_refunds \
                             WHERE return_id = $1 AND state <> 'rejected'",
                        )
                        .bind(return_id),
                    )
                    .await?;
                if let Err(e) = refundable(worth, taken, amount.amount_minor()) {
                    return refuse(e.code());
                }
                // The sale's row is locked, so concurrent requests are
                // counted in turn: cash back only up to the cash it kept.
                let (kept, taken_on_sale): (i64, i64) = tx
                    .fetch_optional(
                        sqlx::query_as(
                            "SELECT (SELECT coalesce(sum(t.amount_minor), 0)::bigint \
                                       FROM retail.tenders t \
                                      WHERE t.sale_id = $1 AND t.origin = 'cash'), \
                                    (SELECT coalesce(sum(r.amount_minor), 0)::bigint \
                                       FROM retail.cash_refunds r \
                                       JOIN retail.returns rt ON rt.id = r.return_id \
                                      WHERE rt.sale_id = $1 AND r.state <> 'rejected')",
                        )
                        .bind(sale_id),
                    )
                    .await?
                    .ok_or(sqlx::Error::RowNotFound)?;
                if let Err(e) = cash_refundable(kept, taken_on_sale, amount.amount_minor()) {
                    return refuse(e.code());
                }
                let refund_id = new_id();
                tx.execute(
                    sqlx::query(
                        "INSERT INTO retail.cash_refunds (id, organization_id, return_id, \
                           currency, amount_minor, requested_by_user_id, device_ref, \
                           cashier_session_ref, state, requested_at, version) \
                         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, 'requested', \
                           clock_timestamp(), 1)",
                    )
                    .bind(refund_id)
                    .bind(tx.organization_id().as_uuid())
                    .bind(return_id)
                    .bind(&currency)
                    .bind(amount.amount_minor())
                    .bind(user_id)
                    .bind(device)
                    .bind(cashier_session),
                )
                .await?;
                Ok(Decision::Commit {
                    result: json_of(tx, refund_json!(), refund_id).await?,
                    audit: Audit::new("request_cash_refund", "cash_refund", refund_id),
                    events: vec![Event::new(
                        "cash_refund.requested",
                        1,
                        "cash_refund",
                        refund_id,
                        1,
                        json!({
                            "refund_id": refund_id,
                            "return_id": return_id,
                            "currency": currency,
                            "amount_minor": amount.amount_minor(),
                            "requested_by_user_id": user_id,
                        }),
                    )],
                })
            })
        },
    )
    .await
}

/// workflow's decision on a cash refund, as `approval.decided` carries it.
#[derive(Debug, Clone, Copy)]
pub struct DecidedRefund {
    pub approval_id: Uuid,
    pub refund_id: Uuid,
    pub approved: bool,
    pub approver_user_id: Uuid,
}

/// `record_refund_decision`: a system command keyed by the
/// `approval.decided` event's id (R4: the approval authorizes this one
/// refund, and retail rechecks it). A requested refund becomes authorized
/// or rejected. Stored refusals: `refund_not_found`, `refund_not_requested`.
pub async fn record_refund_decision(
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
        "record_refund_decision",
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
                            "SELECT state FROM retail.cash_refunds WHERE id = $1 FOR UPDATE",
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
                        "UPDATE retail.cash_refunds SET state = $2, approval_ref = $3, \
                         decided_at = clock_timestamp(), version = version + 1 WHERE id = $1",
                    )
                    .bind(decided.refund_id)
                    .bind(next.as_str())
                    .bind(decided.approval_id),
                )
                .await?;
                Ok(Decision::Commit {
                    result: json!({
                        "refund_id": decided.refund_id,
                        "state": next.as_str(),
                        "approval_id": decided.approval_id,
                    }),
                    audit: Audit::new("record_refund_decision", "cash_refund", decided.refund_id),
                    events: vec![],
                })
            })
        },
    )
    .await
}

/// `execute_cash_refund` (POS-15): at a till terminal, permission
/// `till.operate`, sensitive, by the opener of the till's open session.
/// Stored refusals: `refund_not_found` (also another organization's),
/// `refund_not_authorized` (requested, rejected or already paid out),
/// `session_closed` (no open session on the device's till), `not_permitted`
/// (someone else opened it), `insufficient_cash` (the session's expected
/// cash is less than the refund). Records a `refund_out` cash movement of the
/// refund's amount in that session. Publishes `cash_refund.executed`.
///
/// The session is locked `FOR UPDATE` before its expected cash is read, so
/// payouts from one till take turns and never spend the same cash; sales
/// lock it `FOR SHARE` and only add cash, except abandoning a partly paid
/// sale, which hands cash back and locks it `FOR UPDATE` too.
pub async fn execute_cash_refund(
    pool: &PgPool,
    cashier: &Cashier,
    key: IdempotencyKey,
    correlation_id: &str,
    refund_id: Uuid,
) -> Result<Completed, CommandError> {
    let command = Command::new(
        "execute_cash_refund",
        key,
        Fingerprint::new(1, refund_id.as_bytes()),
        correlation_id,
    )
    .sensitive()
    .target("cash_refund", refund_id);
    let (device_till, user_id) = (cashier.till_id(), cashier.user_id());
    CommandTx::run_pos(
        pool,
        cashier,
        OPERATE,
        command,
        move |tx: &mut CommandTx<Retail>| {
            Box::pin(async move {
                // Retail's lifecycle only (POS-26).
                if let Some(refusal) = require_product(tx, Product::Retail).await? {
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
                let found: Option<(String, i64, String, i32)> = tx
                    .fetch_optional(
                        sqlx::query_as(
                            "SELECT state, amount_minor, currency::text, version \
                             FROM retail.cash_refunds WHERE id = $1 FOR UPDATE",
                        )
                        .bind(refund_id),
                    )
                    .await?;
                let Some((state, amount, currency, version)) = found else {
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
                        "UPDATE retail.cash_refunds SET state = 'executed', \
                         executed_by_user_id = $2, executed_at = clock_timestamp(), \
                         till_session_id = $3, version = version + 1 WHERE id = $1",
                    )
                    .bind(refund_id)
                    .bind(user_id)
                    .bind(session_id),
                )
                .await?;
                Ok(Decision::Commit {
                    result: json_of(tx, refund_json!(), refund_id).await?,
                    audit: Audit::new("execute_cash_refund", "cash_refund", refund_id),
                    events: vec![Event::new(
                        "cash_refund.executed",
                        1,
                        "cash_refund",
                        refund_id,
                        i64::from(version) + 1,
                        json!({
                            "refund_id": refund_id,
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

/// Reads one row as JSON: a member needs `sale.read`; a terminal needs
/// `refund.request`.
async fn read_json(
    pool: &PgPool,
    reader: SaleReader<'_>,
    query: &'static str,
    id: Uuid,
) -> Result<Option<Value>, CommandError> {
    let text: Option<(String,)> = match reader {
        SaleReader::Member(signed_in) => {
            let mut tx = ReadTx::<Retail>::begin_member(pool, signed_in, Some(READ)).await?;
            let text = tx.fetch_optional(sqlx::query_as(query).bind(id)).await?;
            tx.finish().await?;
            text
        }
        SaleReader::Terminal(cashier) => {
            let mut tx = ReadTx::<Retail>::begin_pos(pool, cashier, Some(REQUEST_REFUND)).await?;
            let text = tx.fetch_optional(sqlx::query_as(query).bind(id)).await?;
            tx.finish().await?;
            text
        }
    };
    text.map(|(text,)| parse(&text))
        .transpose()
        .map_err(CommandError::Database)
}

/// A return of the session organization, as [`record_return`] returns it.
pub async fn read_return(
    pool: &PgPool,
    reader: SaleReader<'_>,
    return_id: Uuid,
) -> Result<Option<Value>, CommandError> {
    read_json(pool, reader, return_json!(), return_id).await
}

/// A cash refund of the session organization, as
/// [`request_cash_refund`] returns it.
pub async fn read_cash_refund(
    pool: &PgPool,
    reader: SaleReader<'_>,
    refund_id: Uuid,
) -> Result<Option<Value>, CommandError> {
    read_json(pool, reader, refund_json!(), refund_id).await
}
