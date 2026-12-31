//! Restaurant bills (04 §8.4; V5, decided by Mwapsam 26 Dec 2026): an open
//! order is the work and a bill is the money. Any cashier at the order's till
//! produces one bill for the whole order, which freezes its live lines, their
//! prices and the tax rate in force, and the order is `billed`. Only the till
//! session's opener takes its tenders, by a sale's rules (one cash tender for
//! the whole bill, or recorded and split tenders when `POS_RECORDED_TENDERS`
//! is on); the tender that covers it pays it, issues its receipt number from
//! the till's series, closes the order and takes tracked products out of
//! stock, in the same transaction. Before any tender, the cashier who
//! produced it, or anyone at the till holding `till.manage`, voids it with a
//! reason, which reopens the order. Every command first checks the
//! organization runs Restaurant (POS-26).
//!
//! A split (V5) bills the order as 2 to 20 parts, by lines or into equal
//! parts, each its own bill with its own tenders, tax and receipt number. The
//! order closes, and its tracked products leave stock once, when the last
//! part is paid; voiding any part voids every part, only while no part has a
//! tender, and reopens the order.
//!
//! A bill's cash enters the till session as one `bill_in` movement a cash
//! tender: what the till keeps (received less change).
//!
//! Lock order (TX-6): the till session, then the order, then the bill, then
//! the till (for the receipt number), then stock levels.

use scanpay_tx::{
    Audit, Cashier, Command, CommandError, CommandTx, Completed, Decision, Event, Fingerprint,
    ReadTx, domain::Retail,
};
use scanpay_types::{Currency, IdempotencyKey, Money, Product, new_id};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use super::organization_product::{require_product, require_product_for_read};
use super::restaurant_order::OrderPage;
use super::sale::{canonical_tender, currency};
use super::stock::{take_out_billed, take_out_split};
use crate::domain::restaurant_bill::{
    BillBalance, BillSplit, BillStatus, bill_total, check_line_parts, check_may_void, equal_parts,
    settle_bill_tender, void_reason,
};
use crate::domain::restaurant_order::{OrderStatus, check_open};
use crate::domain::sale::{SaleLine, TenderIntent, TenderKind, receipt_number};
use crate::domain::tax::{self, TaxRate};

const CREATE: &str = "sale.create";

/// One bill as the API shows it; `$1` is the bill id.
macro_rules! bill_json {
    () => {
        "SELECT json_build_object( \
           'bill_id', b.id, \
           'order_id', b.order_id, \
           'status', b.status, \
           'currency', b.currency::text, \
           'total_minor', b.total_minor, \
           'paid_minor', p.paid, \
           'remaining_minor', CASE WHEN b.status = 'open' THEN b.total_minor - p.paid ELSE 0 END, \
           'tax', CASE WHEN b.tax_rate_bp IS NULL THEN NULL ELSE json_build_object( \
                    'rate_percent', to_char(b.tax_rate_bp / 100.0, 'FM990.00'), \
                    'tax_minor', b.tax_minor, \
                    'net_minor', b.total_minor - b.tax_minor) END, \
           'receipt_number', b.receipt_number, \
           'lines', COALESCE((SELECT json_agg(json_build_object( \
                       'line_no', l.line_no, \
                       'product_id', l.product_ref, \
                       'product_name', l.product_name, \
                       'base_price_minor', l.base_price_minor, \
                       'unit_price_minor', l.unit_price_minor, \
                       'quantity', l.quantity, \
                       'line_total_minor', l.line_total_minor, \
                       'modifiers', COALESCE((SELECT json_agg(json_build_object( \
                           'modifier_id', m.modifier_ref, \
                           'name', m.modifier_name, \
                           'price_change_minor', m.price_change_minor) ORDER BY m.position) \
                         FROM retail.restaurant_bill_line_modifiers m \
                         WHERE m.organization_id = l.organization_id AND m.bill_id = l.bill_id \
                           AND m.line_no = l.line_no), '[]'::json), \
                       'choices', COALESCE((SELECT json_agg(json_build_object( \
                           'choice_id', c.choice_ref, \
                           'name', c.choice_name, \
                           'option_id', c.option_ref, \
                           'option_name', c.option_name, \
                           'price_change_minor', c.price_change_minor) ORDER BY c.position) \
                         FROM retail.restaurant_bill_line_choices c \
                         WHERE c.organization_id = l.organization_id AND c.bill_id = l.bill_id \
                           AND c.line_no = l.line_no), '[]'::json)) ORDER BY l.line_no) \
                     FROM retail.restaurant_bill_lines l \
                     WHERE l.organization_id = b.organization_id AND l.bill_id = b.id), '[]'::json), \
           'tenders', COALESCE((SELECT json_agg(json_build_object( \
                       'tender_id', t.id, \
                       'origin', t.origin, \
                       'amount_minor', t.amount_minor, \
                       'cash_received_minor', t.cash_received_minor, \
                       'change_minor', t.change_minor, \
                       'method', t.method, \
                       'reference', t.reference, \
                       'recorded_at', to_char(t.recorded_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"')) \
                       ORDER BY t.recorded_at, t.id) \
                     FROM retail.restaurant_bill_tenders t \
                     WHERE t.organization_id = b.organization_id AND t.bill_id = b.id), '[]'::json), \
           'split', CASE WHEN b.split_id IS NULL THEN NULL ELSE json_build_object( \
                      'split_id', b.split_id, \
                      'kind', b.split_kind, \
                      'part_no', b.part_no, \
                      'parts', b.part_count) END, \
           'void_reason', b.void_reason, \
           'version', b.version, \
           'produced_at', to_char(b.produced_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'), \
           'completed_at', to_char(b.completed_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"') \
         )::text \
         FROM retail.restaurant_bills b \
         CROSS JOIN LATERAL (SELECT COALESCE(sum(amount_minor), 0)::bigint AS paid \
                             FROM retail.restaurant_bill_tenders \
                             WHERE organization_id = b.organization_id AND bill_id = b.id) p \
         WHERE b.id = $1"
    };
}

/// The bill JSON query (`$1` the bill id), for the receipts module.
pub(super) const fn bill_json_text() -> &'static str {
    bill_json!()
}

fn parse(text: &str) -> Result<Value, sqlx::Error> {
    serde_json::from_str(text).map_err(|e| sqlx::Error::Decode(Box::new(e)))
}

fn refuse(code: &'static str) -> Result<Decision, sqlx::Error> {
    Ok(Decision::Refuse { code })
}

async fn shown(tx: &mut CommandTx<Retail>, bill: Uuid) -> Result<Value, sqlx::Error> {
    let text: String = tx
        .fetch_scalar(sqlx::query_scalar(bill_json!()).bind(bill))
        .await?;
    parse(&text)
}

async fn holds_till_manage(tx: &mut CommandTx<Retail>, user: Uuid) -> Result<bool, sqlx::Error> {
    tx.fetch_scalar(
        sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM organization.member_permissions_v1 \
             WHERE user_id = $1 AND permission_code = 'till.manage' \
               AND membership_status = 'active')",
        )
        .bind(user),
    )
    .await
}

/// One live line of an order: line number, product, name, unit price (with
/// its modifiers), quantity, its record, and its product's price.
type LiveLine = (i16, Uuid, String, i64, i32, i32, i64);

/// An open order of this till, locked and ready to bill.
struct Billing {
    session_id: Uuid,
    currency: Currency,
    lines: Vec<LiveLine>,
    total: Money,
    rate: Option<(i16, TaxRate)>,
}

/// Who produces a bill, from the cashier session.
#[derive(Clone, Copy)]
struct Producer {
    till: Uuid,
    user: Uuid,
    device: Uuid,
    session_ref: Uuid,
}

impl Producer {
    fn of(cashier: &Cashier) -> Self {
        Self {
            till: cashier.till_id(),
            user: cashier.user_id(),
            device: cashier.device_id(),
            session_ref: cashier.cashier_session_id(),
        }
    }
}

/// One bill to write: its total, the lines it freezes, and its place in a
/// split (id, kind, part number, parts), if any.
struct Part<'a> {
    total: Money,
    lines: Vec<&'a LiveLine>,
    split: Option<(Uuid, &'static str, i16, i16)>,
}

fn priced(line: &LiveLine, currency: Currency) -> Result<SaleLine, sqlx::Error> {
    Ok(SaleLine {
        quantity: u32::try_from(line.4)
            .map_err(|_| sqlx::Error::Protocol("a negative quantity".into()))?,
        unit_price: Money::new(line.3, currency),
    })
}

/// Locks the order's session and the order, checks it can be billed, and
/// reads its live lines (the latest record of each, without removed ones),
/// their total and the tax rate in force. Refusals: `order_not_found` (also
/// another till's or another organization's), `order_not_open`,
/// `session_closed`, `order_empty`.
async fn prepare_billing(
    tx: &mut CommandTx<Retail>,
    till: Uuid,
    order_id: Uuid,
) -> Result<Result<Billing, &'static str>, sqlx::Error> {
    let session: Option<(Uuid,)> = tx
        .fetch_optional(
            sqlx::query_as(
                "SELECT o.till_session_id FROM retail.restaurant_orders o \
                 JOIN retail.till_sessions ts \
                   ON ts.id = o.till_session_id \
                  AND ts.organization_id = o.organization_id \
                 WHERE o.id = $1 AND ts.till_id = $2",
            )
            .bind(order_id)
            .bind(till),
        )
        .await?;
    let Some((session_id,)) = session else {
        return Ok(Err("order_not_found"));
    };
    let (session_state, session_currency): (String, String) = tx
        .fetch_optional(
            sqlx::query_as(
                "SELECT state, currency::text FROM retail.till_sessions \
                 WHERE id = $1 FOR SHARE",
            )
            .bind(session_id),
        )
        .await?
        .ok_or_else(|| sqlx::Error::Protocol("an order's session is missing".into()))?;
    let (status,): (String,) = tx
        .fetch_optional(
            sqlx::query_as("SELECT status FROM retail.restaurant_orders WHERE id = $1 FOR UPDATE")
                .bind(order_id),
        )
        .await?
        .ok_or_else(|| sqlx::Error::Protocol("an order vanished".into()))?;
    let status = OrderStatus::parse(&status)
        .map_err(|_| sqlx::Error::Protocol("an order has an unknown status".into()))?;
    if let Err(refusal) = check_open(status) {
        return Ok(Err(refusal.code()));
    }
    if session_state != "open" {
        return Ok(Err("session_closed"));
    }

    let organization = tx.organization_id().as_uuid();
    type Row = (i16, Uuid, String, i64, Option<i32>, i32, i64);
    let lines: Vec<Row> = tx
        .fetch_all(
            sqlx::query_as(
                "SELECT line_no, product_ref, product_name, unit_price_minor, quantity, seq, \
                        base_price_minor \
                 FROM retail.restaurant_order_live_lines($1, $2) ORDER BY line_no",
            )
            .bind(organization)
            .bind(order_id),
        )
        .await?;
    let lines: Vec<LiveLine> = lines
        .into_iter()
        .map(|(no, product, name, price, quantity, seq, base)| {
            quantity
                .map(|q| (no, product, name, price, q, seq, base))
                .ok_or_else(|| sqlx::Error::Protocol("a live line has no quantity".into()))
        })
        .collect::<Result<_, _>>()?;
    let currency = currency(&session_currency)?;
    let priced_lines: Vec<SaleLine> = lines
        .iter()
        .map(|line| priced(line, currency))
        .collect::<Result<_, _>>()?;
    let total = match bill_total(&priced_lines) {
        Ok(total) => total,
        Err(refusal) => return Ok(Err(refusal.code())),
    };

    let rate: Option<(i16,)> = tx
        .fetch_optional(sqlx::query_as(
            "SELECT rate_bp FROM retail.tax_rates \
             WHERE effective_from <= clock_timestamp() \
             ORDER BY effective_from DESC, created_at DESC, id DESC LIMIT 1",
        ))
        .await?;
    let rate = rate
        .map(|(bp,)| {
            u16::try_from(bp)
                .ok()
                .and_then(TaxRate::from_basis_points)
                .map(|rate| (bp, rate))
                .ok_or_else(|| sqlx::Error::Protocol("tax rate out of range".into()))
        })
        .transpose()?;
    Ok(Ok(Billing {
        session_id,
        currency,
        lines,
        total,
        rate,
    }))
}

/// Writes one open bill (or one part of a split) with its frozen lines, its
/// tax part at the rate in force, and a server-issued id.
async fn insert_bill(
    tx: &mut CommandTx<Retail>,
    producer: &Producer,
    billing: &Billing,
    order_id: Uuid,
    part: Part<'_>,
) -> Result<Uuid, sqlx::Error> {
    let (tax_rate_bp, tax_minor) = match billing.rate {
        None => (None, None),
        Some((bp, rate)) => (
            Some(bp),
            Some(tax::split(part.total.amount_minor(), rate).tax_minor),
        ),
    };
    let (split_id, split_kind, part_no, part_count) = match part.split {
        None => (None, None, None, None),
        Some((id, kind, no, count)) => (Some(id), Some(kind), Some(no), Some(count)),
    };
    let organization = tx.organization_id().as_uuid();
    let bill_id = new_id();
    tx.execute(
        sqlx::query(
            "INSERT INTO retail.restaurant_bills \
               (id, organization_id, order_id, till_session_id, till_id, status, \
                currency, total_minor, tax_rate_bp, tax_minor, produced_by_user_id, \
                device_ref, cashier_session_ref, produced_at, version, \
                split_id, split_kind, part_no, part_count) \
             VALUES ($1, $2, $3, $4, $5, 'open', $6, $7, $8, $9, $10, $11, $12, \
                     clock_timestamp(), 1, $13, $14, $15, $16)",
        )
        .bind(bill_id)
        .bind(organization)
        .bind(order_id)
        .bind(billing.session_id)
        .bind(producer.till)
        .bind(billing.currency.as_str())
        .bind(part.total.amount_minor())
        .bind(tax_rate_bp)
        .bind(tax_minor)
        .bind(producer.user)
        .bind(producer.device)
        .bind(producer.session_ref)
        .bind(split_id)
        .bind(split_kind)
        .bind(part_no)
        .bind(part_count),
    )
    .await?;
    if !part.lines.is_empty() {
        let line_nos: Vec<i16> = part.lines.iter().map(|l| l.0).collect();
        let products: Vec<Uuid> = part.lines.iter().map(|l| l.1).collect();
        let names: Vec<String> = part.lines.iter().map(|l| l.2.clone()).collect();
        let prices: Vec<i64> = part.lines.iter().map(|l| l.3).collect();
        let quantities: Vec<i32> = part.lines.iter().map(|l| l.4).collect();
        let seqs: Vec<i32> = part.lines.iter().map(|l| l.5).collect();
        let bases: Vec<i64> = part.lines.iter().map(|l| l.6).collect();
        tx.execute(
            sqlx::query(
                "INSERT INTO retail.restaurant_bill_lines \
                   (organization_id, bill_id, line_no, product_ref, product_name, \
                    base_price_minor, unit_price_minor, quantity, line_total_minor) \
                 SELECT $1, $2, x.no, x.product, x.name, x.base, x.price, x.quantity, \
                        x.price * x.quantity \
                 FROM unnest($3::smallint[], $4::uuid[], $5::text[], $6::bigint[], \
                             $7::int[], $8::bigint[]) \
                      AS x(no, product, name, price, quantity, base)",
            )
            .bind(organization)
            .bind(bill_id)
            .bind(&line_nos)
            .bind(&products)
            .bind(&names)
            .bind(&prices)
            .bind(&quantities)
            .bind(&bases),
        )
        .await?;
        // Each line's modifiers, frozen as its record carries them.
        tx.execute(
            sqlx::query(
                "INSERT INTO retail.restaurant_bill_line_modifiers \
                   (organization_id, bill_id, line_no, position, modifier_ref, modifier_name, \
                    price_change_minor) \
                 SELECT $1, $2, x.no, m.position, m.modifier_ref, m.modifier_name, \
                        m.price_change_minor \
                 FROM unnest($3::smallint[], $4::int[]) AS x(no, seq) \
                 JOIN retail.restaurant_order_line_modifiers m \
                   ON m.organization_id = $1 AND m.order_id = $5 AND m.seq = x.seq",
            )
            .bind(organization)
            .bind(bill_id)
            .bind(&line_nos)
            .bind(&seqs)
            .bind(order_id),
        )
        .await?;
        // Its answers too (V33).
        tx.execute(
            sqlx::query(
                "INSERT INTO retail.restaurant_bill_line_choices \
                   (organization_id, bill_id, line_no, position, choice_ref, option_ref, \
                    choice_name, option_name, price_change_minor) \
                 SELECT $1, $2, x.no, c.position, c.choice_ref, c.option_ref, c.choice_name, \
                        c.option_name, c.price_change_minor \
                 FROM unnest($3::smallint[], $4::int[]) AS x(no, seq) \
                 JOIN retail.restaurant_order_line_choices c \
                   ON c.organization_id = $1 AND c.order_id = $5 AND c.seq = x.seq",
            )
            .bind(organization)
            .bind(bill_id)
            .bind(&line_nos)
            .bind(&seqs)
            .bind(order_id),
        )
        .await?;
    }
    Ok(bill_id)
}

async fn mark_billed(tx: &mut CommandTx<Retail>, order_id: Uuid) -> Result<(), sqlx::Error> {
    tx.execute(
        sqlx::query(
            "UPDATE retail.restaurant_orders SET status = 'billed', version = version + 1 \
             WHERE id = $1",
        )
        .bind(order_id),
    )
    .await?;
    Ok(())
}

/// `produce_bill` (V5): permission `sale.create`, by any cashier at the
/// order's till. Freezes the order's live lines (the latest record of each,
/// without removed ones), their prices and the tax rate in force into one
/// open bill, with a server-issued id, and marks the order `billed`, so it
/// takes no more line changes and can't be cancelled. Refusals stored:
/// `product_not_enabled`, `order_not_found` (also another till's or another
/// organization's), `order_not_open` (billed, closed or cancelled),
/// `session_closed`, `order_empty`. Audited.
pub async fn produce_bill(
    pool: &PgPool,
    cashier: &Cashier,
    key: IdempotencyKey,
    correlation_id: &str,
    order_id: Uuid,
) -> Result<Completed, CommandError> {
    let canonical = order_id.to_string();
    let command = Command::new(
        "produce_bill",
        key,
        Fingerprint::new(1, canonical.as_bytes()),
        correlation_id,
    );
    let producer = Producer::of(cashier);
    CommandTx::run_pos(
        pool,
        cashier,
        CREATE,
        command,
        |tx: &mut CommandTx<Retail>| {
            Box::pin(async move {
                if let Some(refusal) = require_product(tx, Product::Restaurant).await? {
                    return Ok(refusal);
                }
                let billing = match prepare_billing(tx, producer.till, order_id).await? {
                    Ok(billing) => billing,
                    Err(code) => return refuse(code),
                };
                let part = Part {
                    total: billing.total,
                    lines: billing.lines.iter().collect(),
                    split: None,
                };
                let bill_id = insert_bill(tx, &producer, &billing, order_id, part).await?;
                mark_billed(tx, order_id).await?;
                Ok(Decision::Commit {
                    result: shown(tx, bill_id).await?,
                    audit: Audit::new("produce_bill", "restaurant_bill", bill_id),
                    events: vec![],
                })
            })
        },
    )
    .await
}

/// `produce_split_bill` (V5): permission `sale.create`, by any cashier at
/// the order's till. Bills the order as a split of 2 to 20 parts, each its
/// own open bill with its own tax part at the rate in force: into equal parts
/// (`BillSplit::Equal`; the last takes the remainder, none under 1 ngwee),
/// or by lines (`BillSplit::Lines`; each live line whole in exactly one part,
/// which freezes it). The order is `billed`. Refusals stored: those of
/// `produce_bill`, and `split_parts_invalid`, `split_too_small`,
/// `split_lines_mismatch`. Audited against the order.
pub async fn produce_split_bill(
    pool: &PgPool,
    cashier: &Cashier,
    key: IdempotencyKey,
    correlation_id: &str,
    order_id: Uuid,
    how: BillSplit,
) -> Result<Completed, CommandError> {
    let canonical = format!("{order_id}|{}", how.canonical());
    let command = Command::new(
        "produce_split_bill",
        key,
        Fingerprint::new(1, canonical.as_bytes()),
        correlation_id,
    );
    let producer = Producer::of(cashier);
    CommandTx::run_pos(
        pool,
        cashier,
        CREATE,
        command,
        |tx: &mut CommandTx<Retail>| {
            let (producer, how) = (producer, how.clone());
            Box::pin(async move {
                if let Some(refusal) = require_product(tx, Product::Restaurant).await? {
                    return Ok(refusal);
                }
                let billing = match prepare_billing(tx, producer.till, order_id).await? {
                    Ok(billing) => billing,
                    Err(code) => return refuse(code),
                };
                let parts: Vec<(Money, Vec<&LiveLine>)> = match &how {
                    BillSplit::Equal(count) => match equal_parts(billing.total, *count) {
                        Ok(amounts) => amounts.into_iter().map(|a| (a, vec![])).collect(),
                        Err(refusal) => return refuse(refusal.code()),
                    },
                    BillSplit::Lines(parts) => {
                        let live: Vec<i16> = billing.lines.iter().map(|l| l.0).collect();
                        if let Err(refusal) = check_line_parts(&live, parts) {
                            return refuse(refusal.code());
                        }
                        let mut out = Vec::with_capacity(parts.len());
                        for numbers in parts {
                            let lines: Vec<&LiveLine> = billing
                                .lines
                                .iter()
                                .filter(|l| numbers.contains(&l.0))
                                .collect();
                            let priced_lines: Vec<SaleLine> = lines
                                .iter()
                                .map(|l| priced(l, billing.currency))
                                .collect::<Result<_, _>>()?;
                            let total = match bill_total(&priced_lines) {
                                Ok(total) => total,
                                Err(refusal) => return refuse(refusal.code()),
                            };
                            out.push((total, lines));
                        }
                        out
                    }
                };
                let split_id = new_id();
                let count = i16::try_from(parts.len())
                    .map_err(|_| sqlx::Error::Protocol("too many parts".into()))?;
                let mut bills = Vec::with_capacity(parts.len());
                for (no, (total, lines)) in (1..).zip(parts) {
                    let part = Part {
                        total,
                        lines,
                        split: Some((split_id, how.kind(), no, count)),
                    };
                    bills.push(insert_bill(tx, &producer, &billing, order_id, part).await?);
                }
                mark_billed(tx, order_id).await?;
                let mut shown_bills = Vec::with_capacity(bills.len());
                for bill in bills {
                    shown_bills.push(shown(tx, bill).await?);
                }
                Ok(Decision::Commit {
                    result: json!({
                        "order_id": order_id,
                        "split_id": split_id,
                        "kind": how.kind(),
                        "bills": shown_bills,
                    }),
                    audit: Audit::new("produce_split_bill", "restaurant_order", order_id),
                    events: vec![],
                })
            })
        },
    )
    .await
}

/// A bill locked at this till with what its tenders already hold.
struct LockedBill {
    order_id: Uuid,
    status: BillStatus,
    total: Money,
    applied: Money,
    tenders: i64,
    session_id: Uuid,
    session_open: bool,
    session_opener: Uuid,
    producer: Uuid,
    /// The split this bill is a part of, if any.
    split_id: Option<Uuid>,
}

/// Locks the bill's session, its order and the bill, in that order; `None`
/// for another till's or another organization's bill.
async fn lock_bill(
    tx: &mut CommandTx<Retail>,
    till: Uuid,
    bill: Uuid,
) -> Result<Option<LockedBill>, sqlx::Error> {
    let found: Option<(Uuid, Uuid)> = tx
        .fetch_optional(
            sqlx::query_as(
                "SELECT till_session_id, order_id FROM retail.restaurant_bills \
                 WHERE id = $1 AND till_id = $2",
            )
            .bind(bill)
            .bind(till),
        )
        .await?;
    let Some((session_id, order_id)) = found else {
        return Ok(None);
    };
    let (session_state, session_opener): (String, Uuid) = tx
        .fetch_optional(
            sqlx::query_as(
                "SELECT state, opened_by_user_id FROM retail.till_sessions \
                 WHERE id = $1 FOR SHARE",
            )
            .bind(session_id),
        )
        .await?
        .ok_or_else(|| sqlx::Error::Protocol("a bill's session is missing".into()))?;
    tx.execute(
        sqlx::query("SELECT 1 FROM retail.restaurant_orders WHERE id = $1 FOR UPDATE")
            .bind(order_id),
    )
    .await?;
    let (status, total, bill_currency, producer, split_id): (
        String,
        i64,
        String,
        Uuid,
        Option<Uuid>,
    ) = tx
        .fetch_optional(
            sqlx::query_as(
                "SELECT status, total_minor, currency::text, produced_by_user_id, split_id \
                 FROM retail.restaurant_bills WHERE id = $1 FOR UPDATE",
            )
            .bind(bill),
        )
        .await?
        .ok_or_else(|| sqlx::Error::Protocol("a bill vanished".into()))?;
    let (applied, tenders): (i64, i64) = tx
        .fetch_optional(
            sqlx::query_as(
                "SELECT COALESCE(sum(amount_minor), 0)::bigint, count(*) \
                 FROM retail.restaurant_bill_tenders WHERE bill_id = $1",
            )
            .bind(bill),
        )
        .await?
        .ok_or(sqlx::Error::RowNotFound)?;
    let currency = currency(&bill_currency)?;
    Ok(Some(LockedBill {
        order_id,
        status: BillStatus::parse(&status)
            .map_err(|_| sqlx::Error::Protocol("a bill has an unknown status".into()))?,
        total: Money::new(total, currency),
        applied: Money::new(applied, currency),
        tenders,
        session_id,
        session_open: session_state == "open",
        session_opener,
        producer,
        split_id,
    }))
}

/// `tender_bill` (V5; V25): permission `sale.create`, only by the till
/// session's opener at the bill's till (`not_permitted`), by a sale's rules:
/// the client's figures are compared, never trusted (`total_mismatch`,
/// `change_mismatch`, `underpaid`), an amount over what is left is refused
/// (`amount_exceeds_remaining`), and with `split_enabled` off only one cash
/// tender for the whole bill is accepted (`tender_kind_disabled`). A cash
/// tender puts what the till keeps on the session as one `bill_in`
/// movement; a recorded one moves no cash. The tender that covers the bill
/// pays it, issues its receipt number from the till's series, closes the
/// order (its table is free again) and takes its tracked products out of
/// stock, and publishes `restaurant_bill.completed`. Also refused, stored:
/// `product_not_enabled`, `bill_not_found` (also another till's or another
/// organization's), `bill_not_open`, `session_closed`, `too_many_tenders`,
/// `tender_amount_invalid`. Audited as `tender_bill`, or, for a recorded
/// tender, `record_external_bill_tender`.
pub async fn tender_bill(
    pool: &PgPool,
    cashier: &Cashier,
    key: IdempotencyKey,
    correlation_id: &str,
    bill_id: Uuid,
    intent: TenderIntent,
    split_enabled: bool,
) -> Result<Completed, CommandError> {
    let canonical = canonical_tender(bill_id, &intent);
    let recorded = matches!(intent.kind, TenderKind::Recorded { .. });
    let action = if recorded {
        "record_external_bill_tender"
    } else {
        "tender_bill"
    };
    let mut command = Command::new(
        "tender_bill",
        key,
        Fingerprint::new(1, canonical.as_bytes()),
        correlation_id,
    );
    if recorded {
        command = command.sensitive().target("restaurant_bill", bill_id);
    }
    let (till, user) = (cashier.till_id(), cashier.user_id());
    CommandTx::run_pos(
        pool,
        cashier,
        CREATE,
        command,
        |tx: &mut CommandTx<Retail>| {
            let intent = intent.clone();
            Box::pin(async move {
                if let Some(refusal) = require_product(tx, Product::Restaurant).await? {
                    return Ok(refusal);
                }
                let Some(bill) = lock_bill(tx, till, bill_id).await? else {
                    return refuse("bill_not_found");
                };
                // One person answers for the drawer at cash-up.
                if bill.session_opener != user {
                    return refuse("not_permitted");
                }
                let balance = BillBalance {
                    status: bill.status,
                    total: bill.total,
                    applied: bill.applied,
                    tenders: bill.tenders,
                };
                let settlement = match settle_bill_tender(balance, intent.clone(), split_enabled) {
                    Ok(settlement) => settlement,
                    Err(refusal) => return refuse(refusal.code()),
                };
                if !bill.session_open {
                    return refuse("session_closed");
                }

                let organization = tx.organization_id().as_uuid();
                let (origin, method, reference) = match &intent.kind {
                    TenderKind::Cash { .. } => ("cash", None, None),
                    TenderKind::Recorded { method, reference } => (
                        "recorded_external",
                        Some(method.as_str()),
                        reference.as_deref(),
                    ),
                };
                tx.execute(
                    sqlx::query(
                        "INSERT INTO retail.restaurant_bill_tenders \
                           (id, organization_id, bill_id, origin, currency, amount_minor, \
                            cash_received_minor, change_minor, method, reference, \
                            recorded_by_user_id, recorded_at) \
                         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, \
                                 clock_timestamp())",
                    )
                    .bind(new_id())
                    .bind(organization)
                    .bind(bill_id)
                    .bind(origin)
                    .bind(settlement.applied.currency().as_str())
                    .bind(settlement.applied.amount_minor())
                    .bind(settlement.received.amount_minor())
                    .bind(settlement.change.amount_minor())
                    .bind(method)
                    .bind(reference)
                    .bind(user),
                )
                .await?;
                if origin == "cash" {
                    tx.execute(
                        sqlx::query(
                            "INSERT INTO retail.cash_movements \
                               (id, organization_id, till_session_id, kind, amount_minor, \
                                source_ref, occurred_at) \
                             VALUES ($1, $2, $3, 'bill_in', $4, $5, clock_timestamp())",
                        )
                        .bind(new_id())
                        .bind(organization)
                        .bind(bill.session_id)
                        .bind(settlement.applied.amount_minor())
                        .bind(bill_id),
                    )
                    .await?;
                }
                let audit = Audit::new(action, "restaurant_bill", bill_id);
                if !settlement.completes {
                    return Ok(Decision::Commit {
                        result: shown(tx, bill_id).await?,
                        audit,
                        events: vec![],
                    });
                }

                let (till_code, seq): (String, i64) = tx
                    .fetch_optional(
                        sqlx::query_as(
                            "SELECT code, next_receipt_seq FROM retail.tills \
                             WHERE id = $1 FOR UPDATE",
                        )
                        .bind(till),
                    )
                    .await?
                    .ok_or_else(|| sqlx::Error::Protocol("a bill's till is missing".into()))?;
                tx.execute(
                    sqlx::query(
                        "UPDATE retail.tills SET next_receipt_seq = next_receipt_seq + 1 \
                         WHERE id = $1",
                    )
                    .bind(till),
                )
                .await?;
                tx.execute(
                    sqlx::query(
                        "UPDATE retail.restaurant_bills \
                         SET status = 'paid', receipt_number = $2, \
                             completed_at = clock_timestamp(), version = version + 1 \
                         WHERE id = $1",
                    )
                    .bind(bill_id)
                    .bind(receipt_number(&till_code, seq)),
                )
                .await?;
                // The order lock serializes every bill of the order, so the
                // other parts' statuses can't change under this read.
                let last_part: bool = match bill.split_id {
                    None => true,
                    Some(split) => {
                        tx.fetch_scalar(
                            sqlx::query_scalar(
                                "SELECT NOT EXISTS (SELECT 1 FROM retail.restaurant_bills \
                                 WHERE split_id = $1 AND status <> 'paid')",
                            )
                            .bind(split),
                        )
                        .await?
                    }
                };
                if last_part {
                    tx.execute(
                        sqlx::query(
                            "UPDATE retail.restaurant_orders \
                             SET status = 'closed', version = version + 1 WHERE id = $1",
                        )
                        .bind(bill.order_id),
                    )
                    .await?;
                    match bill.split_id {
                        None => take_out_billed(tx, bill_id, user).await?,
                        Some(_) => take_out_split(tx, bill.order_id, bill_id, user).await?,
                    }
                }
                let (cash_minor, recorded_minor): (i64, i64) = tx
                    .fetch_optional(
                        sqlx::query_as(
                            "SELECT COALESCE(sum(amount_minor) FILTER (WHERE origin = 'cash'), \
                                             0)::bigint, \
                                    COALESCE(sum(amount_minor) FILTER \
                                             (WHERE origin = 'recorded_external'), 0)::bigint \
                             FROM retail.restaurant_bill_tenders WHERE bill_id = $1",
                        )
                        .bind(bill_id),
                    )
                    .await?
                    .ok_or(sqlx::Error::RowNotFound)?;
                Ok(Decision::Commit {
                    result: shown(tx, bill_id).await?,
                    audit,
                    // An open bill is version 1; paying it is its only other
                    // version, however many tenders it took.
                    events: vec![Event::new(
                        "restaurant_bill.completed",
                        1,
                        "restaurant_bill",
                        bill_id,
                        2,
                        json!({
                            "bill_id": bill_id,
                            "order_id": bill.order_id,
                            "split_id": bill.split_id,
                            "currency": bill.total.currency().as_str(),
                            "amount_minor": bill.total.amount_minor(),
                            "cash_minor": cash_minor,
                            "recorded_external_minor": recorded_minor,
                        }),
                    )],
                })
            })
        },
    )
    .await
}

/// `void_bill` (V5): permission `sale.create`, at the bill's till, by the
/// cashier who produced it or by anyone there holding `till.manage` (Owner,
/// Manager), with a reason (`reason_required`, `reason_too_long`,
/// `reason_invalid`, before the transaction), only before any tender. The
/// voided bill stays on record and its order is open again, to take more
/// lines and be billed anew. Refusals stored: `product_not_enabled`,
/// `bill_not_found` (also another till's or another organization's),
/// `bill_not_open`, `bill_has_tender`, `void_not_allowed`. Audited, and the
/// bill records who voided it.
pub async fn void_bill(
    pool: &PgPool,
    cashier: &Cashier,
    key: IdempotencyKey,
    correlation_id: &str,
    bill_id: Uuid,
    reason: &str,
) -> Result<Completed, CommandError> {
    let reason = void_reason(reason).map_err(|e| CommandError::Refused(e.code()))?;
    let canonical = format!("{bill_id}|{reason}");
    let command = Command::new(
        "void_bill",
        key,
        Fingerprint::new(1, canonical.as_bytes()),
        correlation_id,
    );
    let (till, user) = (cashier.till_id(), cashier.user_id());
    CommandTx::run_pos(
        pool,
        cashier,
        CREATE,
        command,
        |tx: &mut CommandTx<Retail>| {
            let reason = reason.clone();
            Box::pin(async move {
                if let Some(refusal) = require_product(tx, Product::Restaurant).await? {
                    return Ok(refusal);
                }
                let Some(bill) = lock_bill(tx, till, bill_id).await? else {
                    return refuse("bill_not_found");
                };
                let producer = bill.producer == user;
                let manages = !producer && holds_till_manage(tx, user).await?;
                // A split is voided whole, so a tender on any part counts.
                let tenders = match bill.split_id {
                    None => bill.tenders,
                    Some(split) => {
                        tx.execute(
                            sqlx::query(
                                "SELECT 1 FROM retail.restaurant_bills WHERE split_id = $1 \
                                 ORDER BY part_no FOR UPDATE",
                            )
                            .bind(split),
                        )
                        .await?;
                        tx.fetch_scalar(
                            sqlx::query_scalar(
                                "SELECT count(*) FROM retail.restaurant_bill_tenders t \
                                 JOIN retail.restaurant_bills b \
                                   ON b.organization_id = t.organization_id AND b.id = t.bill_id \
                                 WHERE b.split_id = $1",
                            )
                            .bind(split),
                        )
                        .await?
                    }
                };
                if let Err(refusal) = check_may_void(bill.status, tenders, producer, manages) {
                    return refuse(refusal.code());
                }
                tx.execute(
                    sqlx::query(
                        "UPDATE retail.restaurant_bills \
                         SET status = 'voided', void_reason = $2, voided_by_user_id = $3, \
                             voided_at = clock_timestamp(), version = version + 1 \
                         WHERE id = $1 OR (split_id IS NOT NULL AND split_id = $4)",
                    )
                    .bind(bill_id)
                    .bind(&reason)
                    .bind(user)
                    .bind(bill.split_id),
                )
                .await?;
                tx.execute(
                    sqlx::query(
                        "UPDATE retail.restaurant_orders SET status = 'open', version = version + 1 \
                         WHERE id = $1",
                    )
                    .bind(bill.order_id),
                )
                .await?;
                Ok(Decision::Commit {
                    result: shown(tx, bill_id).await?,
                    audit: Audit::new("void_bill", "restaurant_bill", bill_id),
                    events: vec![],
                })
            })
        },
    )
    .await
}

/// One bill of the cashier's till, as it stands, or none (also for another
/// till's or another organization's). `product_not_enabled` outside
/// Restaurant.
pub async fn get_bill(
    pool: &PgPool,
    cashier: &Cashier,
    bill_id: Uuid,
) -> Result<Option<Value>, CommandError> {
    let mut tx = ReadTx::<Retail>::begin_pos(pool, cashier, None).await?;
    require_product_for_read(&mut tx, Product::Restaurant).await?;
    let text: Option<(String,)> = tx
        .fetch_optional(
            sqlx::query_as(concat!(bill_json!(), " AND b.till_id = $2"))
                .bind(bill_id)
                .bind(cashier.till_id()),
        )
        .await?;
    tx.finish().await?;
    text.map(|(text,)| serde_json::from_str(&text))
        .transpose()
        .map_err(|e| CommandError::Database(sqlx::Error::Decode(Box::new(e))))
}

/// `list_unpaid_bills` (V5): at a till, the billed, unpaid orders of every
/// till session in that till's branch, oldest first, each with every live
/// part of its bill, paid parts included, so a till that restarts finds
/// what is still to pay. A page at a time after the order `after`; a bill
/// is still read, paid and voided only at its own till. Refused
/// `product_not_enabled` outside Restaurant.
pub async fn list_unpaid_bills(
    pool: &PgPool,
    cashier: &Cashier,
    after: Option<Uuid>,
    limit: u16,
) -> Result<OrderPage, CommandError> {
    let mut tx = ReadTx::<Retail>::begin_pos(pool, cashier, None).await?;
    require_product_for_read(&mut tx, Product::Restaurant).await?;
    let rows: Vec<(Uuid, String)> = tx
        .fetch_all(
            sqlx::query_as(
                "SELECT o.id, json_build_object( \
                   'order_id', o.id, \
                   'call_number', o.call_number, \
                   'table_id', o.table_id, \
                   'table_name', rt.name, \
                   'till_session_id', o.till_session_id, \
                   'till_code', t.code, \
                   'created_at', to_char(o.created_at AT TIME ZONE 'UTC', \
                                         'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'), \
                   'currency', ts.currency::text, \
                   'total_minor', s.total_minor, \
                   'remaining_minor', s.remaining_minor, \
                   'bills', s.bills)::text \
                 FROM retail.till_sessions ts \
                 JOIN retail.tills t ON t.id = ts.till_id AND t.organization_id = ts.organization_id \
                 JOIN retail.restaurant_orders o \
                   ON o.organization_id = ts.organization_id AND o.till_session_id = ts.id \
                 LEFT JOIN retail.restaurant_tables rt \
                   ON rt.organization_id = o.organization_id AND rt.id = o.table_id \
                 CROSS JOIN LATERAL (SELECT sum(b.total_minor)::bigint AS total_minor, \
                     sum(r.remaining)::bigint AS remaining_minor, \
                     json_agg(json_build_object( \
                       'bill_id', b.id, \
                       'part_no', b.part_no, \
                       'status', b.status, \
                       'total_minor', b.total_minor, \
                       'remaining_minor', r.remaining) ORDER BY b.part_no) AS bills \
                   FROM retail.restaurant_bills b \
                   CROSS JOIN LATERAL (SELECT b.total_minor \
                       - COALESCE(sum(bt.amount_minor), 0)::bigint AS remaining \
                     FROM retail.restaurant_bill_tenders bt \
                     WHERE bt.organization_id = b.organization_id AND bt.bill_id = b.id) r \
                   WHERE b.organization_id = o.organization_id AND b.order_id = o.id \
                     AND b.status <> 'voided') s \
                 WHERE ts.branch_ref = (SELECT branch_ref FROM retail.tills WHERE id = $1) \
                   AND o.id IN (SELECT order_id FROM retail.restaurant_bills WHERE status = 'open') \
                   AND ($2::uuid IS NULL OR (o.created_at, o.id) > \
                        (SELECT a.created_at, a.id FROM retail.restaurant_orders a \
                          WHERE a.id = $2)) \
                 ORDER BY o.created_at, o.id LIMIT $3",
            )
            .bind(cashier.till_id())
            .bind(after)
            .bind(i64::from(limit) + 1),
        )
        .await?;
    tx.finish().await?;
    let more = rows.len() > usize::from(limit);
    let mut orders = Vec::with_capacity(rows.len());
    let mut last = None;
    for (id, text) in rows.into_iter().take(usize::from(limit)) {
        orders.push(parse(&text).map_err(CommandError::Database)?);
        last = Some(id);
    }
    Ok(OrderPage {
        orders,
        next_cursor: if more { last } else { None },
    })
}
