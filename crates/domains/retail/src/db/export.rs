//! Data export (Phase 2; POS-18; migrations `20261221000001` and
//! `20261221000002`): the organization's finished records as CSV, streamed
//! and never stored (D-13).
//!
//! Starting an export is a sensitive command, so its audit record (who, what
//! and which period) is committed before a row is read. The rows then come a
//! page at a time, each page its own short read, authorized afresh: a slow
//! caller holds no transaction open, and a member who may no longer export
//! gets no further page.
//!
//! A branch (U6) limits the four period exports to the records made in it: a
//! sale or a till session in its own branch, a return in the branch of its
//! sale, a refund in the branch of the till session that paid it out. The
//! catalogue is the organization's, so a branch does not apply to it.
//!
//! The records themselves never change once finished, so pages read apart
//! agree. A record that finishes while its export runs may be left out; one
//! that finished before is always there.

use scanpay_tx::{
    Audit, Command, CommandError, CommandTx, Decision, Fingerprint, Outcome, ReadTx, SignedIn,
    domain::Retail,
};
use scanpay_types::{IdempotencyKey, new_id};
use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;

use super::organization_product::require_product;
use crate::domain::export::{Export, csv_line};
use scanpay_types::Product;

/// Decided by Mwapsam 21 Dec 2026: Owner, Manager and Finance.
const EXPORT: &str = "data.export";

/// A time as the period's days are: `2026-03-09T01:30:00+02:00`. Zambia has
/// kept UTC+2 all year since before any record here.
macro_rules! lusaka {
    ($column:literal) => {
        concat!(
            "to_char(",
            $column,
            " AT TIME ZONE 'Africa/Lusaka', 'YYYY-MM-DD\"T\"HH24:MI:SS\"+02:00\"')"
        )
    };
}

/// The records after a position, oldest first: `$1`, `$2` and `$3` are where
/// the last page ended (time, id and line), `$4` the period's last day,
/// `$5` the page size and `$6` the branch, or NULL for every branch. Each row is its own position and its values, in the
/// order of `Export::columns`.
const SALES: &str = concat!(
    "SELECT s.completed_at::text, s.id, l.line_no, ARRAY[ \
       s.id::text, r.number, ",
    lusaka!("s.completed_at"),
    ", s.created_by_user_id::text, k.code, s.till_session_id::text, l.line_no::text, \
       l.product_ref::text, l.product_name, l.quantity::text, l.unit_price_minor::text, \
       l.line_total_minor::text, s.currency, \
       CASE WHEN t.recorded = 0 THEN 'cash' \
            WHEN t.cash = 0 THEN 'recorded_external' ELSE 'split' END, \
       t.cash::text, t.recorded::text, \
       to_char(s.tax_rate_bp / 100.0, 'FM990.00'), \
       CASE WHEN l.line_no = 1 THEN s.tax_minor::text END, ts.branch_ref::text] \
     FROM retail.pos_sales s \
     JOIN retail.till_sessions ts \
       ON ts.organization_id = s.organization_id AND ts.id = s.till_session_id \
     JOIN retail.sale_lines l ON l.organization_id = s.organization_id AND l.sale_id = s.id \
     CROSS JOIN LATERAL ( \
       SELECT coalesce(sum(p.amount_minor) FILTER (WHERE p.origin = 'cash'), 0)::bigint AS cash, \
              coalesce(sum(p.amount_minor) FILTER (WHERE p.origin = 'recorded_external'), \
                       0)::bigint AS recorded \
       FROM retail.tenders p \
       WHERE p.organization_id = s.organization_id AND p.sale_id = s.id) t \
     JOIN retail.receipts r ON r.organization_id = s.organization_id AND r.sale_id = s.id \
     JOIN retail.tills k ON k.organization_id = r.organization_id AND k.id = r.till_id \
     WHERE s.state = 'completed' AND s.completed_at >= $1::timestamptz \
       AND s.completed_at < ($4::date + 1)::timestamp AT TIME ZONE 'Africa/Lusaka' \
       AND ($6::uuid IS NULL OR ts.branch_ref = $6) \
       AND (s.completed_at, s.id, l.line_no) > ($1::timestamptz, $2, $3) \
     ORDER BY s.completed_at, s.id, l.line_no LIMIT $5"
);

const RETURNS: &str = concat!(
    "SELECT r.authorized_at::text, r.id, rl.line_no, ARRAY[ \
       r.id::text, r.sale_id::text, n.number, ",
    lusaka!("r.authorized_at"),
    ", r.authorized_by_user_id::text, rl.line_no::text, l.product_ref::text, l.product_name, \
       rl.quantity::text, rl.amount_minor::text, r.currency, r.reason, \
       to_char(ps.tax_rate_bp / 100.0, 'FM990.00'), \
       CASE WHEN ps.tax_rate_bp IS NOT NULL \
             AND rl.line_no = (SELECT min(m.line_no) FROM retail.return_lines m \
                               WHERE m.organization_id = r.organization_id \
                                 AND m.return_id = r.id) \
            THEN ((r.amount_minor * ps.tax_rate_bp * 2 + (10000 + ps.tax_rate_bp)) \
                  / (2 * (10000 + ps.tax_rate_bp)))::text END, ts.branch_ref::text] \
     FROM retail.returns r \
     JOIN retail.pos_sales ps ON ps.organization_id = r.organization_id AND ps.id = r.sale_id \
     JOIN retail.till_sessions ts \
       ON ts.organization_id = ps.organization_id AND ts.id = ps.till_session_id \
     JOIN retail.return_lines rl \
       ON rl.organization_id = r.organization_id AND rl.return_id = r.id \
     JOIN retail.sale_lines l \
       ON l.organization_id = rl.organization_id AND l.sale_id = rl.sale_id \
      AND l.line_no = rl.line_no \
     JOIN retail.receipts n ON n.organization_id = r.organization_id AND n.sale_id = r.sale_id \
     WHERE r.authorized_at >= $1::timestamptz \
       AND r.authorized_at < ($4::date + 1)::timestamp AT TIME ZONE 'Africa/Lusaka' \
       AND ($6::uuid IS NULL OR ts.branch_ref = $6) \
       AND (r.authorized_at, r.id, rl.line_no) > ($1::timestamptz, $2, $3) \
     ORDER BY r.authorized_at, r.id, rl.line_no LIMIT $5"
);

const CASH_REFUNDS: &str = concat!(
    "SELECT f.executed_at::text, f.id, 0::smallint, ARRAY[ \
       f.id::text, f.return_id::text, r.sale_id::text, n.number, ",
    lusaka!("f.requested_at"),
    ", f.requested_by_user_id::text, f.approval_ref::text, ",
    lusaka!("f.executed_at"),
    ", f.executed_by_user_id::text, k.code, f.till_session_id::text, f.amount_minor::text, \
       f.currency, s.branch_ref::text] \
     FROM retail.cash_refunds f \
     JOIN retail.returns r ON r.organization_id = f.organization_id AND r.id = f.return_id \
     JOIN retail.receipts n ON n.organization_id = r.organization_id AND n.sale_id = r.sale_id \
     JOIN retail.till_sessions s \
       ON s.organization_id = f.organization_id AND s.id = f.till_session_id \
     JOIN retail.tills k ON k.organization_id = s.organization_id AND k.id = s.till_id \
     WHERE f.state = 'executed' AND f.executed_at >= $1::timestamptz \
       AND f.executed_at < ($4::date + 1)::timestamp AT TIME ZONE 'Africa/Lusaka' \
       AND ($6::uuid IS NULL OR s.branch_ref = $6) \
       AND (f.executed_at, f.id, 0::smallint) > ($1::timestamptz, $2, $3) \
     ORDER BY f.executed_at, f.id LIMIT $5"
);

const TILL_SESSIONS: &str = concat!(
    "SELECT s.closed_at::text, s.id, 0::smallint, ARRAY[ \
       s.id::text, k.code, ",
    lusaka!("s.opened_at"),
    ", s.opened_by_user_id::text, ",
    lusaka!("s.closed_at"),
    ", s.closed_by_user_id::text, s.float_minor::text, s.expected_cash_minor::text, \
       s.counted_cash_minor::text, s.variance_minor::text, s.variance_approval_ref::text, \
       s.currency, s.branch_ref::text] \
     FROM retail.till_sessions s \
     JOIN retail.tills k ON k.organization_id = s.organization_id AND k.id = s.till_id \
     WHERE s.state = 'closed' AND s.closed_at >= $1::timestamptz \
       AND s.closed_at < ($4::date + 1)::timestamp AT TIME ZONE 'Africa/Lusaka' \
       AND ($6::uuid IS NULL OR s.branch_ref = $6) \
       AND (s.closed_at, s.id, 0::smallint) > ($1::timestamptz, $2, $3) \
     ORDER BY s.closed_at, s.id LIMIT $5"
);

/// Paid Restaurant bills (V5), one row a bill. Who took the payment is the
/// till session's opener, who alone tenders a bill. A bill paid by shares
/// (V32) lists every share's receipt, as number:amount:tax.
const RESTAURANT_BILLS: &str = concat!(
    "SELECT b.completed_at::text, b.id, 0::smallint, ARRAY[ \
       b.id::text, b.receipt_number, ",
    lusaka!("b.completed_at"),
    ", s.opened_by_user_id::text, b.produced_by_user_id::text, b.order_id::text, \
       o.call_number::text, o.table_id::text, t.name, b.split_kind, b.part_no::text, \
       b.part_count::text, k.code, b.till_session_id::text, b.total_minor::text, b.currency, \
       p.cash::text, p.recorded::text, to_char(b.tax_rate_bp / 100.0, 'FM990.00'), \
       b.tax_minor::text, s.branch_ref::text, \
       (SELECT string_agg(concat(h.receipt_number, ':', h.amount_minor, ':', h.tax_minor), '; ' \
                          ORDER BY h.paid_at, h.id) \
        FROM retail.restaurant_bill_shares h \
        WHERE h.organization_id = b.organization_id AND h.bill_id = b.id \
          AND h.state = 'paid')] \
     FROM retail.restaurant_bills b \
     JOIN retail.restaurant_orders o ON o.organization_id = b.organization_id AND o.id = b.order_id \
     LEFT JOIN retail.restaurant_tables t \
       ON t.organization_id = o.organization_id AND t.id = o.table_id \
     JOIN retail.till_sessions s \
       ON s.organization_id = b.organization_id AND s.id = b.till_session_id \
     JOIN retail.tills k ON k.organization_id = b.organization_id AND k.id = b.till_id \
     CROSS JOIN LATERAL ( \
       SELECT coalesce(sum(x.amount_minor) FILTER (WHERE x.origin = 'cash'), 0)::bigint AS cash, \
              coalesce(sum(x.amount_minor) FILTER (WHERE x.origin = 'recorded_external'), \
                       0)::bigint AS recorded \
       FROM retail.restaurant_bill_tenders x \
       WHERE x.organization_id = b.organization_id AND x.bill_id = b.id) p \
     WHERE b.status = 'paid' AND b.completed_at >= $1::timestamptz \
       AND b.completed_at < ($4::date + 1)::timestamp AT TIME ZONE 'Africa/Lusaka' \
       AND ($6::uuid IS NULL OR s.branch_ref = $6) \
       AND (b.completed_at, b.id, 0::smallint) > ($1::timestamptz, $2, $3) \
     ORDER BY b.completed_at, b.id LIMIT $5"
);

/// Paid-out refunds of Restaurant bills (V5), one row a dish; the refund's
/// value, cash and tax are on its first dish only. `branch_id` is where the
/// cash was paid out, as a cash refund's is; `bill_branch_id` the bill's.
const RESTAURANT_BILL_REFUNDS: &str = concat!(
    "SELECT f.executed_at::text, f.id, l.line_no, ARRAY[ \
       f.id::text, f.bill_id::text, b.receipt_number, ",
    lusaka!("f.requested_at"),
    ", f.requested_by_user_id::text, f.approval_ref::text, f.decided_by_user_id::text, ",
    lusaka!("f.executed_at"),
    ", f.executed_by_user_id::text, k.code, f.till_session_id::text, l.line_no::text, \
       l.product_ref::text, l.product_name, l.quantity::text, l.amount_minor::text, \
       CASE WHEN l.line_no = m.first THEN f.value_minor::text END, \
       CASE WHEN l.line_no = m.first THEN f.amount_minor::text END, \
       f.currency, f.reason, to_char(b.tax_rate_bp / 100.0, 'FM990.00'), \
       CASE WHEN l.line_no = m.first \
            THEN ((f.value_minor * b.tax_rate_bp * 2 + (10000 + b.tax_rate_bp)) \
                  / (2 * (10000 + b.tax_rate_bp)))::text END, \
       s.branch_ref::text, bs.branch_ref::text] \
     FROM retail.restaurant_bill_refunds f \
     JOIN retail.restaurant_bill_refund_lines l \
       ON l.organization_id = f.organization_id AND l.refund_id = f.id \
     CROSS JOIN LATERAL (SELECT min(x.line_no) AS first \
                           FROM retail.restaurant_bill_refund_lines x \
                          WHERE x.organization_id = f.organization_id \
                            AND x.refund_id = f.id) m \
     JOIN retail.restaurant_bills b \
       ON b.organization_id = f.organization_id AND b.id = f.bill_id \
     JOIN retail.till_sessions bs \
       ON bs.organization_id = b.organization_id AND bs.id = b.till_session_id \
     JOIN retail.till_sessions s \
       ON s.organization_id = f.organization_id AND s.id = f.till_session_id \
     JOIN retail.tills k ON k.organization_id = s.organization_id AND k.id = s.till_id \
     WHERE f.state = 'executed' AND f.executed_at >= $1::timestamptz \
       AND f.executed_at < ($4::date + 1)::timestamp AT TIME ZONE 'Africa/Lusaka' \
       AND ($6::uuid IS NULL OR s.branch_ref = $6) \
       AND (f.executed_at, f.id, l.line_no) > ($1::timestamptz, $2, $3) \
     ORDER BY f.executed_at, f.id, l.line_no LIMIT $5"
);

/// The tickets of paid Transit ticket sales (V2), one row a ticket, in the
/// order the sales were paid. Who took the payment is the till session's
/// opener; a valid ticket of a trip no longer scheduled shows `expired`; a
/// sale's money and tax are on its first ticket only.
const TRANSIT_TICKETS: &str = concat!(
    "SELECT s.completed_at::text, s.id, k.ticket_no::smallint, ARRAY[ \
       k.id::text, s.id::text, k.ticket_no::text, s.receipt_number, ",
    lusaka!("s.completed_at"),
    ", ts.opened_by_user_id::text, s.created_by_user_id::text, k.trip_id::text, \
       t.route_id::text, r.name, ",
    lusaka!("t.departs_at"),
    ", k.origin::text, \
       (SELECT o.name FROM retail.transit_route_stops o \
         WHERE o.organization_id = k.organization_id AND o.route_id = t.route_id \
           AND o.position = k.origin), \
       k.destination::text, \
       (SELECT o.name FROM retail.transit_route_stops o \
         WHERE o.organization_id = k.organization_id AND o.route_id = t.route_id \
           AND o.position = k.destination), \
       k.seat_no::text, k.amount_minor::text, k.currency::text, \
       CASE WHEN k.status = 'valid' AND t.status <> 'scheduled' THEN 'expired' \
            ELSE k.status END, ",
    lusaka!("k.validated_at"),
    ", f.amount_minor::text, ",
    lusaka!("f.executed_at"),
    ", c.code, s.till_session_id::text, \
       CASE WHEN k.ticket_no = 1 THEN p.cash::text END, \
       CASE WHEN k.ticket_no = 1 THEN p.recorded::text END, \
       CASE WHEN k.ticket_no = 1 THEN to_char(s.tax_rate_bp / 100.0, 'FM990.00') END, \
       CASE WHEN k.ticket_no = 1 THEN s.tax_minor::text END, \
       ts.branch_ref::text] \
     FROM retail.transit_ticket_sales s \
     JOIN retail.transit_tickets k ON k.organization_id = s.organization_id AND k.sale_id = s.id \
     JOIN retail.transit_trips t ON t.organization_id = k.organization_id AND t.id = k.trip_id \
     JOIN retail.transit_routes r ON r.organization_id = t.organization_id AND r.id = t.route_id \
     JOIN retail.till_sessions ts \
       ON ts.organization_id = s.organization_id AND ts.id = s.till_session_id \
     JOIN retail.tills c ON c.organization_id = s.organization_id AND c.id = s.till_id \
     LEFT JOIN retail.transit_ticket_refunds f \
       ON f.organization_id = k.organization_id AND f.ticket_id = k.id \
      AND f.state = 'executed' \
     CROSS JOIN LATERAL ( \
       SELECT coalesce(sum(x.amount_minor) FILTER (WHERE x.origin = 'cash'), 0)::bigint AS cash, \
              coalesce(sum(x.amount_minor) FILTER (WHERE x.origin = 'recorded_external'), \
                       0)::bigint AS recorded \
       FROM retail.transit_ticket_tenders x \
       WHERE x.organization_id = s.organization_id AND x.sale_id = s.id) p \
     WHERE s.status = 'paid' AND s.completed_at >= $1::timestamptz \
       AND s.completed_at < ($4::date + 1)::timestamp AT TIME ZONE 'Africa/Lusaka' \
       AND ($6::uuid IS NULL OR ts.branch_ref = $6) \
       AND (s.completed_at, s.id, k.ticket_no::smallint) > ($1::timestamptz, $2, $3) \
     ORDER BY s.completed_at, s.id, k.ticket_no LIMIT $5"
);

/// The whole catalogue by id: `$1` the last id read, `$2` the page size.
const PRODUCTS: &str = concat!(
    "SELECT p.created_at::text, p.id, 0::smallint, ARRAY[ \
       p.id::text, p.name, p.sku, p.barcode, p.active::text, p.unit_price_minor::text, \
       p.currency, ",
    lusaka!("p.created_at"),
    ", ",
    lusaka!("p.updated_at"),
    "] \
     FROM retail.products p WHERE p.id > $1 ORDER BY p.id LIMIT $2"
);

/// A row: its position (time, id and line), then its values.
type Row = (String, Uuid, i16, Vec<Option<String>>);

/// An export that has been audited and may be read, page by page.
#[derive(Debug)]
pub struct RunningExport {
    pool: PgPool,
    signed_in: SignedIn,
    export: Export,
    branch: Option<Uuid>,
    rows_a_page: u16,
    /// Where the next page starts; `None` once the last is read.
    after: Option<(String, Uuid, i16)>,
    header_due: bool,
}

impl RunningExport {
    /// Records the export (`data.export`, sensitive: a refusal is audited
    /// too). An export changes nothing and is never replayed, so it takes no
    /// key from the caller: each start is one audit record. A `branch` that
    /// isn't the organization's is refused `branch_not_found` after that
    /// record, so a member without `data.export` learns nothing about it.
    pub async fn start(
        pool: &PgPool,
        signed_in: &SignedIn,
        correlation_id: &str,
        export: Export,
        branch: Option<Uuid>,
        rows_a_page: u16,
    ) -> Result<Self, CommandError> {
        let action = match export {
            Export::Sales(_) => "export_sales",
            Export::Products => "export_products",
            Export::Returns(_) => "export_returns",
            Export::CashRefunds(_) => "export_cash_refunds",
            Export::TillSessions(_) => "export_till_sessions",
            Export::RestaurantBills(_) => "export_restaurant_bills",
            Export::RestaurantBillRefunds(_) => "export_restaurant_bill_refunds",
            Export::TransitTickets(_) => "export_transit_tickets",
        };
        let mut scope = export.period().map_or_else(
            || "everything".to_owned(),
            |period| format!("{} to {}", period.from(), period.to()),
        );
        let branch = branch.filter(|_| export.period().is_some());
        if let Some(branch) = branch {
            scope = format!("{scope}, branch {branch}");
        }
        // Bills are Restaurant's (V5) and tickets Transit's (V2): another
        // product's export of them is refused, and audited as refused.
        let only = match export {
            Export::RestaurantBills(_) | Export::RestaurantBillRefunds(_) => {
                Some(Product::Restaurant)
            }
            Export::TransitTickets(_) => Some(Product::Transit),
            _ => None,
        };
        let id = new_id();
        let key: IdempotencyKey = id.to_string().parse().expect("a new id is a valid key");
        let command = Command::new(
            action,
            key,
            Fingerprint::new(1, scope.as_bytes()),
            correlation_id,
        )
        .sensitive();
        // The branch is checked inside the command, after authorization, so an
        // export for a branch that isn't the organization's is a refusal and
        // never recorded as an export that happened (R9).
        let started = CommandTx::run_member(
            pool,
            signed_in,
            EXPORT,
            command,
            |tx: &mut CommandTx<Retail>| {
                let audit = Audit::new(action, "data_export", id).reason(scope.clone());
                Box::pin(async move {
                    let refused = match only {
                        Some(product) => require_product(tx, product).await?,
                        None => None,
                    };
                    if let Some(refused) = refused {
                        return Ok(refused);
                    }
                    if let Some(branch) = branch {
                        let found: Option<(Uuid,)> = tx
                            .fetch_optional(
                                sqlx::query_as("SELECT id FROM shared.branch_v1 WHERE id = $1")
                                    .bind(branch),
                            )
                            .await?;
                        if found.is_none() {
                            return Ok(Decision::Refuse {
                                code: "branch_not_found",
                            });
                        }
                    }
                    Ok(Decision::Commit {
                        result: json!({ "export_id": id }),
                        audit,
                        events: vec![],
                    })
                })
            },
        )
        .await?;
        if let Outcome::Refused(code) = started.outcome {
            return Err(CommandError::Refused(match code.as_str() {
                "branch_not_found" => "branch_not_found",
                "product_not_enabled" => "product_not_enabled",
                _ => "not_permitted",
            }));
        }
        let from = export
            .period()
            .map(|period| format!("{}T00:00:00+02:00", period.from()));
        Ok(Self {
            pool: pool.clone(),
            signed_in: signed_in.clone(),
            export,
            branch,
            rows_a_page,
            after: Some((from.unwrap_or_default(), Uuid::nil(), 0)),
            header_due: true,
        })
    }

    /// The next page of CSV, the first with the header row, or `None` after
    /// the last. A failure part-way must break the caller's download: the
    /// text so far is not the whole export.
    pub async fn next_page(&mut self) -> Result<Option<String>, CommandError> {
        let Some((at, id, line)) = &self.after else {
            return Ok(None);
        };
        let limit = i64::from(self.rows_a_page);
        let query = match self.export {
            Export::Products => sqlx::query_as(PRODUCTS).bind(*id).bind(limit),
            Export::Sales(period) => {
                positioned(SALES, at, *id, *line, period.to(), limit, self.branch)
            }
            Export::Returns(period) => {
                positioned(RETURNS, at, *id, *line, period.to(), limit, self.branch)
            }
            Export::CashRefunds(period) => positioned(
                CASH_REFUNDS,
                at,
                *id,
                *line,
                period.to(),
                limit,
                self.branch,
            ),
            Export::TillSessions(period) => positioned(
                TILL_SESSIONS,
                at,
                *id,
                *line,
                period.to(),
                limit,
                self.branch,
            ),
            Export::RestaurantBills(period) => positioned(
                RESTAURANT_BILLS,
                at,
                *id,
                *line,
                period.to(),
                limit,
                self.branch,
            ),
            Export::RestaurantBillRefunds(period) => positioned(
                RESTAURANT_BILL_REFUNDS,
                at,
                *id,
                *line,
                period.to(),
                limit,
                self.branch,
            ),
            Export::TransitTickets(period) => positioned(
                TRANSIT_TICKETS,
                at,
                *id,
                *line,
                period.to(),
                limit,
                self.branch,
            ),
        };
        let mut tx =
            ReadTx::<Retail>::begin_member(&self.pool, &self.signed_in, Some(EXPORT)).await?;
        let rows: Vec<Row> = tx.fetch_all(query).await?;
        tx.finish().await?;

        let mut text = String::new();
        if std::mem::take(&mut self.header_due) {
            text += &csv_line(self.export.columns().iter().map(|column| Some(*column)));
        }
        for (_, _, _, values) in &rows {
            text += &csv_line(values.iter().map(Option::as_deref));
        }
        let full = rows.len() == usize::from(self.rows_a_page);
        self.after = rows
            .into_iter()
            .last()
            .filter(|_| full)
            .map(|(at, id, line, _)| (at, id, line));
        Ok((!text.is_empty()).then_some(text))
    }
}

fn positioned<'q>(
    query: &'static str,
    at: &'q str,
    id: Uuid,
    line: i16,
    last_day: String,
    limit: i64,
    branch: Option<Uuid>,
) -> sqlx::query::QueryAs<'q, sqlx::Postgres, Row, sqlx::postgres::PgArguments> {
    sqlx::query_as(query)
        .bind(at)
        .bind(id)
        .bind(line)
        .bind(last_day)
        .bind(limit)
        .bind(branch)
}
