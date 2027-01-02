//! Reports (Phase 2; POS-17; migration `20261221000000`): the daily totals
//! and what reads them. The worker adds each completed sale, authorized
//! return and paid-out refund once, from the event its command published;
//! the reports read only those totals, never the live tables (05 §4), so
//! they trail the till by the worker's delay.
//!
//! A sale counts on the Africa/Lusaka day it was completed, a return on the
//! day it was authorized, a refund on the day it was paid out. Net sales are
//! sales less returns; a refund is the cash paid for a return, so it is shown
//! beside them and never subtracted as well.

use scanpay_tx::{
    Audit, Command, CommandError, CommandTx, Completed, Decision, Fingerprint, ReadTx, SignedIn,
    SystemCommand, domain::Retail,
};
use scanpay_types::{IdempotencyKey, OrganizationId, new_id};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use super::offline::{made_in_branch, possible_makers, presumed_maker};
use crate::domain::report::ReportPeriod;

/// DEC-31: Owner, Manager, Finance and Viewer. A Cashier reads only their own
/// till sessions' sales (`sale.read_own`), so no report.
const READ: &str = "sale.read";
/// Owner only (Mwapsam, 25 Dec 2026).
const REBUILD: &str = "report.rebuild";

/// What one event adds to the daily totals: the sale, return, refund or paid
/// Restaurant bill its id names. A paid bill counts as a sale (V5; Mwapsam,
/// 27 Dec 2026).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Counted {
    Sale(Uuid),
    Return(Uuid),
    Refund(Uuid),
    Bill(Uuid),
    /// A paid Transit ticket sale, counted as a sale (V2).
    TicketSale(Uuid),
    /// A paid-out Transit ticket refund, counted as a cash refund (V2).
    TicketRefund(Uuid),
    /// A paid-out refund of a Restaurant bill: its dishes as a return, its
    /// cash as a cash refund (V5).
    BillRefund(Uuid),
}

impl Counted {
    pub fn id(self) -> Uuid {
        match self {
            Self::Sale(id)
            | Self::Return(id)
            | Self::Refund(id)
            | Self::Bill(id)
            | Self::TicketSale(id)
            | Self::TicketRefund(id)
            | Self::BillRefund(id) => id,
        }
    }

    fn target(self) -> &'static str {
        match self {
            Self::Sale(_) => "pos_sale",
            Self::Return(_) => "return",
            Self::Refund(_) => "cash_refund",
            Self::Bill(_) => "restaurant_bill",
            Self::TicketSale(_) => "transit_ticket_sale",
            Self::TicketRefund(_) => "transit_ticket_refund",
            Self::BillRefund(_) => "restaurant_bill_refund",
        }
    }

    /// The row `$1` makes in the marks of what is counted.
    fn kind(self) -> &'static str {
        match self {
            Self::Sale(_) => "sale",
            Self::Return(_) => "return",
            Self::Refund(_) => "refund",
            Self::Bill(_) => "bill",
            Self::TicketSale(_) => "ticket_sale",
            Self::TicketRefund(_) => "ticket_refund",
            Self::BillRefund(_) => "bill_refund",
        }
    }

    /// Adds the items `$1` (ids of one kind) to their members' days, summed
    /// per day so any number of them is one statement, in key order, so two
    /// workers never wait on each other.
    fn member_total(self) -> &'static str {
        match self {
            Self::Sale(_) => SALES_BY_MEMBER,
            Self::Return(_) => RETURNS_BY_MEMBER,
            Self::Refund(_) => REFUNDS_BY_MEMBER,
            Self::Bill(_) => BILLS_BY_MEMBER,
            Self::TicketSale(_) => TICKET_SALES_BY_MEMBER,
            Self::TicketRefund(_) => TICKET_REFUNDS_BY_MEMBER,
            Self::BillRefund(_) => BILL_REFUNDS_BY_MEMBER,
        }
    }

    /// Adds `$1`'s lines to their products' day, in product order, so two
    /// workers never wait on each other. A refund names no product, nor does a
    /// ticket; a split's products come with its part paid last.
    fn product_totals(self) -> Option<&'static str> {
        match self {
            Self::Sale(_) => Some(SALES_BY_PRODUCT),
            Self::Return(_) => Some(RETURNS_BY_PRODUCT),
            Self::Refund(_) | Self::TicketSale(_) | Self::TicketRefund(_) => None,
            Self::Bill(_) => Some(BILLS_BY_PRODUCT),
            Self::BillRefund(_) => Some(BILL_REFUNDS_BY_PRODUCT),
        }
    }
}

const SALES_BY_MEMBER: &str = "INSERT INTO retail.daily_member_totals AS d \
       (organization_id, day, currency, branch_ref, user_ref, sales_count, \
        sales_minor, recorded_external_minor, taxed_sales_minor, tax_minor) \
     SELECT s.organization_id, (s.completed_at AT TIME ZONE 'Africa/Lusaka')::date, \
            s.currency, ts.branch_ref, s.created_by_user_id, count(*), \
            sum(s.payable_minor)::bigint, \
            sum((SELECT coalesce(sum(t.amount_minor), 0) FROM retail.tenders t \
                  WHERE t.organization_id = s.organization_id AND t.sale_id = s.id \
                    AND t.origin = 'recorded_external'))::bigint, \
            sum(CASE WHEN s.tax_rate_bp IS NULL THEN 0 ELSE s.payable_minor END)::bigint, \
            sum(coalesce(s.tax_minor, 0))::bigint \
     FROM retail.pos_sales s \
     JOIN retail.till_sessions ts \
       ON ts.organization_id = s.organization_id AND ts.id = s.till_session_id \
     WHERE s.id = ANY($1::uuid[]) AND s.state = 'completed' \
     GROUP BY 1, 2, 3, 4, 5 ORDER BY 1, 2, 3, 4, 5 \
     ON CONFLICT (organization_id, day, currency, branch_ref, user_ref) DO UPDATE \
     SET sales_count = d.sales_count + excluded.sales_count, \
         sales_minor = d.sales_minor + excluded.sales_minor, \
         recorded_external_minor = d.recorded_external_minor \
                                   + excluded.recorded_external_minor, \
         taxed_sales_minor = d.taxed_sales_minor + excluded.taxed_sales_minor, \
         tax_minor = d.tax_minor + excluded.tax_minor";

const RETURNS_BY_MEMBER: &str = "INSERT INTO retail.daily_member_totals AS d \
       (organization_id, day, currency, branch_ref, user_ref, returns_count, \
        returns_minor, taxed_returns_minor, returns_tax_minor) \
     SELECT r.organization_id, (r.authorized_at AT TIME ZONE 'Africa/Lusaka')::date, \
            r.currency, ts.branch_ref, r.authorized_by_user_id, count(*), \
            sum(r.amount_minor)::bigint, \
            sum(CASE WHEN s.tax_rate_bp IS NULL THEN 0 ELSE r.amount_minor END)::bigint, \
            sum(CASE WHEN s.tax_rate_bp IS NULL THEN 0 \
                     ELSE (r.amount_minor * s.tax_rate_bp * 2 + (10000 + s.tax_rate_bp)) \
                          / (2 * (10000 + s.tax_rate_bp)) END)::bigint \
     FROM retail.returns r \
     JOIN retail.pos_sales s \
       ON s.organization_id = r.organization_id AND s.id = r.sale_id \
     JOIN retail.till_sessions ts \
       ON ts.organization_id = s.organization_id AND ts.id = s.till_session_id \
     WHERE r.id = ANY($1::uuid[]) \
     GROUP BY 1, 2, 3, 4, 5 ORDER BY 1, 2, 3, 4, 5 \
     ON CONFLICT (organization_id, day, currency, branch_ref, user_ref) DO UPDATE \
     SET returns_count = d.returns_count + excluded.returns_count, \
         returns_minor = d.returns_minor + excluded.returns_minor, \
         taxed_returns_minor = d.taxed_returns_minor + excluded.taxed_returns_minor, \
         returns_tax_minor = d.returns_tax_minor + excluded.returns_tax_minor";

const REFUNDS_BY_MEMBER: &str = "INSERT INTO retail.daily_member_totals AS d \
       (organization_id, day, currency, branch_ref, user_ref, refunds_count, \
        refunds_minor) \
     SELECT f.organization_id, (f.executed_at AT TIME ZONE 'Africa/Lusaka')::date, \
            f.currency, ts.branch_ref, f.executed_by_user_id, count(*), \
            sum(f.amount_minor)::bigint \
     FROM retail.cash_refunds f \
     JOIN retail.till_sessions ts \
       ON ts.organization_id = f.organization_id AND ts.id = f.till_session_id \
     WHERE f.id = ANY($1::uuid[]) AND f.state = 'executed' \
     GROUP BY 1, 2, 3, 4, 5 ORDER BY 1, 2, 3, 4, 5 \
     ON CONFLICT (organization_id, day, currency, branch_ref, user_ref) DO UPDATE \
     SET refunds_count = d.refunds_count + excluded.refunds_count, \
         refunds_minor = d.refunds_minor + excluded.refunds_minor";

/// A paid bill is a sale of the till session's opener, who took its payment
/// (V5; Mwapsam, 27 Dec 2026), on the day it was paid.
const BILLS_BY_MEMBER: &str = "INSERT INTO retail.daily_member_totals AS d \
       (organization_id, day, currency, branch_ref, user_ref, sales_count, \
        sales_minor, recorded_external_minor, taxed_sales_minor, tax_minor) \
     SELECT b.organization_id, (b.completed_at AT TIME ZONE 'Africa/Lusaka')::date, \
            b.currency, ts.branch_ref, ts.opened_by_user_id, count(*), \
            sum(b.total_minor)::bigint, \
            sum((SELECT coalesce(sum(t.amount_minor), 0) FROM retail.restaurant_bill_tenders t \
                  WHERE t.organization_id = b.organization_id AND t.bill_id = b.id \
                    AND t.origin = 'recorded_external'))::bigint, \
            sum(CASE WHEN b.tax_rate_bp IS NULL THEN 0 ELSE b.total_minor END)::bigint, \
            sum(coalesce(b.tax_minor, 0))::bigint \
     FROM retail.restaurant_bills b \
     JOIN retail.till_sessions ts \
       ON ts.organization_id = b.organization_id AND ts.id = b.till_session_id \
     WHERE b.id = ANY($1::uuid[]) AND b.status = 'paid' \
     GROUP BY 1, 2, 3, 4, 5 ORDER BY 1, 2, 3, 4, 5 \
     ON CONFLICT (organization_id, day, currency, branch_ref, user_ref) DO UPDATE \
     SET sales_count = d.sales_count + excluded.sales_count, \
         sales_minor = d.sales_minor + excluded.sales_minor, \
         recorded_external_minor = d.recorded_external_minor \
                                   + excluded.recorded_external_minor, \
         taxed_sales_minor = d.taxed_sales_minor + excluded.taxed_sales_minor, \
         tax_minor = d.tax_minor + excluded.tax_minor";

/// A paid ticket sale is a sale of the till session's opener, who took its
/// payment (V2; Mwapsam, 27 Dec 2026), on the day it was paid.
const TICKET_SALES_BY_MEMBER: &str = "INSERT INTO retail.daily_member_totals AS d \
       (organization_id, day, currency, branch_ref, user_ref, sales_count, \
        sales_minor, recorded_external_minor, taxed_sales_minor, tax_minor) \
     SELECT s.organization_id, (s.completed_at AT TIME ZONE 'Africa/Lusaka')::date, \
            s.currency, ts.branch_ref, ts.opened_by_user_id, count(*), \
            sum(s.total_minor)::bigint, \
            sum((SELECT coalesce(sum(t.amount_minor), 0) \
                   FROM retail.transit_ticket_tenders t \
                  WHERE t.organization_id = s.organization_id AND t.sale_id = s.id \
                    AND t.origin = 'recorded_external'))::bigint, \
            sum(CASE WHEN s.tax_rate_bp IS NULL THEN 0 ELSE s.total_minor END)::bigint, \
            sum(coalesce(s.tax_minor, 0))::bigint \
     FROM retail.transit_ticket_sales s \
     JOIN retail.till_sessions ts \
       ON ts.organization_id = s.organization_id AND ts.id = s.till_session_id \
     WHERE s.id = ANY($1::uuid[]) AND s.status = 'paid' \
     GROUP BY 1, 2, 3, 4, 5 ORDER BY 1, 2, 3, 4, 5 \
     ON CONFLICT (organization_id, day, currency, branch_ref, user_ref) DO UPDATE \
     SET sales_count = d.sales_count + excluded.sales_count, \
         sales_minor = d.sales_minor + excluded.sales_minor, \
         recorded_external_minor = d.recorded_external_minor \
                                   + excluded.recorded_external_minor, \
         taxed_sales_minor = d.taxed_sales_minor + excluded.taxed_sales_minor, \
         tax_minor = d.tax_minor + excluded.tax_minor";

/// A paid-out ticket refund is a cash refund of who paid it out, on the day,
/// in the branch of the till session it was paid out of.
const TICKET_REFUNDS_BY_MEMBER: &str = "INSERT INTO retail.daily_member_totals AS d \
       (organization_id, day, currency, branch_ref, user_ref, refunds_count, \
        refunds_minor) \
     SELECT f.organization_id, (f.executed_at AT TIME ZONE 'Africa/Lusaka')::date, \
            f.currency, ts.branch_ref, f.executed_by_user_id, count(*), \
            sum(f.amount_minor)::bigint \
     FROM retail.transit_ticket_refunds f \
     JOIN retail.till_sessions ts \
       ON ts.organization_id = f.organization_id AND ts.id = f.till_session_id \
     WHERE f.id = ANY($1::uuid[]) AND f.state = 'executed' \
     GROUP BY 1, 2, 3, 4, 5 ORDER BY 1, 2, 3, 4, 5 \
     ON CONFLICT (organization_id, day, currency, branch_ref, user_ref) DO UPDATE \
     SET refunds_count = d.refunds_count + excluded.refunds_count, \
         refunds_minor = d.refunds_minor + excluded.refunds_minor";

/// A paid-out refund of a bill counts on the day it was paid out, as Retail's
/// two steps do: its dishes as a return of who approved it, in the bill's
/// branch, with their part of the bill's tax; its cash as a refund of who
/// paid it out, in the branch of the till session it was paid out of. So one
/// refund is one row or two.
const BILL_REFUNDS_BY_MEMBER: &str = "INSERT INTO retail.daily_member_totals AS d \
       (organization_id, day, currency, branch_ref, user_ref, returns_count, \
        returns_minor, taxed_returns_minor, returns_tax_minor, refunds_count, \
        refunds_minor) \
     SELECT x.organization_id, x.day, x.currency, x.branch_ref, x.user_ref, \
            sum(x.returns), sum(x.value)::bigint, sum(x.taxed)::bigint, \
            sum(x.tax)::bigint, sum(x.refunds), sum(x.cash)::bigint \
     FROM (SELECT f.organization_id, (f.executed_at AT TIME ZONE 'Africa/Lusaka')::date AS day, \
                  f.currency, ts.branch_ref, f.decided_by_user_id AS user_ref, \
                  1 AS returns, f.value_minor AS value, \
                  CASE WHEN b.tax_rate_bp IS NULL THEN 0 ELSE f.value_minor END AS taxed, \
                  CASE WHEN b.tax_rate_bp IS NULL THEN 0 \
                       ELSE (f.value_minor * b.tax_rate_bp * 2 + (10000 + b.tax_rate_bp)) \
                            / (2 * (10000 + b.tax_rate_bp)) END AS tax, \
                  0 AS refunds, 0::bigint AS cash \
             FROM retail.restaurant_bill_refunds f \
             JOIN retail.restaurant_bills b \
               ON b.organization_id = f.organization_id AND b.id = f.bill_id \
             JOIN retail.till_sessions ts \
               ON ts.organization_id = b.organization_id AND ts.id = b.till_session_id \
            WHERE f.id = ANY($1::uuid[]) AND f.state = 'executed' \
           UNION ALL \
           SELECT f.organization_id, (f.executed_at AT TIME ZONE 'Africa/Lusaka')::date, \
                  f.currency, ts.branch_ref, f.executed_by_user_id, 0, 0, 0, 0, 1, \
                  f.amount_minor \
             FROM retail.restaurant_bill_refunds f \
             JOIN retail.till_sessions ts \
               ON ts.organization_id = f.organization_id AND ts.id = f.till_session_id \
            WHERE f.id = ANY($1::uuid[]) AND f.state = 'executed') x \
     GROUP BY 1, 2, 3, 4, 5 ORDER BY 1, 2, 3, 4, 5 \
     ON CONFLICT (organization_id, day, currency, branch_ref, user_ref) DO UPDATE \
     SET returns_count = d.returns_count + excluded.returns_count, \
         returns_minor = d.returns_minor + excluded.returns_minor, \
         taxed_returns_minor = d.taxed_returns_minor + excluded.taxed_returns_minor, \
         returns_tax_minor = d.returns_tax_minor + excluded.returns_tax_minor, \
         refunds_count = d.refunds_count + excluded.refunds_count, \
         refunds_minor = d.refunds_minor + excluded.refunds_minor";

/// Its dishes came back to the bill's branch, on the day it was paid out.
const BILL_REFUNDS_BY_PRODUCT: &str = "INSERT INTO retail.daily_product_totals AS d \
       (organization_id, day, currency, branch_ref, product_ref, \
        quantity_returned, returns_minor) \
     SELECT f.organization_id, (f.executed_at AT TIME ZONE 'Africa/Lusaka')::date, \
            f.currency, ts.branch_ref, l.product_ref, sum(l.quantity), \
            sum(l.amount_minor)::bigint \
     FROM retail.restaurant_bill_refunds f \
     JOIN retail.restaurant_bills b \
       ON b.organization_id = f.organization_id AND b.id = f.bill_id \
     JOIN retail.till_sessions ts \
       ON ts.organization_id = b.organization_id AND ts.id = b.till_session_id \
     JOIN retail.restaurant_bill_refund_lines l \
       ON l.organization_id = f.organization_id AND l.refund_id = f.id \
     WHERE f.id = ANY($1::uuid[]) AND f.state = 'executed' \
     GROUP BY 1, 2, 3, 4, 5 ORDER BY 1, 2, 3, 4, 5 \
     ON CONFLICT (organization_id, day, currency, branch_ref, product_ref) \
         DO UPDATE \
     SET quantity_returned = d.quantity_returned + excluded.quantity_returned, \
         returns_minor = d.returns_minor + excluded.returns_minor";

/// A whole bill's products are its lines. A split's are the order's live
/// lines, counted once, with the part paid last (latest `completed_at`, then
/// `part_no`) and only once every part is paid: an equal part has no lines.
const BILLS_BY_PRODUCT: &str = "INSERT INTO retail.daily_product_totals AS d \
       (organization_id, day, currency, branch_ref, product_ref, quantity_sold, \
        sales_minor) \
     SELECT x.organization_id, x.day, x.currency, x.branch_ref, x.product_ref, \
            sum(x.quantity), sum(x.amount)::bigint \
     FROM (SELECT b.organization_id, (b.completed_at AT TIME ZONE 'Africa/Lusaka')::date AS day, \
                  b.currency, ts.branch_ref, l.product_ref, l.quantity, \
                  l.line_total_minor AS amount \
             FROM retail.restaurant_bills b \
             JOIN retail.till_sessions ts \
               ON ts.organization_id = b.organization_id AND ts.id = b.till_session_id \
             JOIN retail.restaurant_bill_lines l \
               ON l.organization_id = b.organization_id AND l.bill_id = b.id \
            WHERE b.id = ANY($1::uuid[]) AND b.status = 'paid' AND b.split_id IS NULL \
           UNION ALL \
           SELECT b.organization_id, (b.completed_at AT TIME ZONE 'Africa/Lusaka')::date, \
                  b.currency, ts.branch_ref, o.product_ref, o.quantity, \
                  o.unit_price_minor * o.quantity \
             FROM retail.restaurant_bills b \
             JOIN retail.till_sessions ts \
               ON ts.organization_id = b.organization_id AND ts.id = b.till_session_id \
             CROSS JOIN LATERAL retail.restaurant_order_live_lines(b.organization_id, b.order_id) o \
            WHERE b.id = ANY($1::uuid[]) AND b.status = 'paid' AND b.split_id IS NOT NULL \
              AND NOT EXISTS ( \
                  SELECT 1 FROM retail.restaurant_bills p \
                   WHERE p.organization_id = b.organization_id AND p.split_id = b.split_id \
                     AND p.id <> b.id \
                     AND (p.status <> 'paid' \
                          OR (p.completed_at, p.part_no) > (b.completed_at, b.part_no)))) x \
     GROUP BY 1, 2, 3, 4, 5 ORDER BY 1, 2, 3, 4, 5 \
     ON CONFLICT (organization_id, day, currency, branch_ref, product_ref) \
         DO UPDATE \
     SET quantity_sold = d.quantity_sold + excluded.quantity_sold, \
         sales_minor = d.sales_minor + excluded.sales_minor";

const SALES_BY_PRODUCT: &str = "INSERT INTO retail.daily_product_totals AS d \
       (organization_id, day, currency, branch_ref, product_ref, quantity_sold, \
        sales_minor) \
     SELECT s.organization_id, (s.completed_at AT TIME ZONE 'Africa/Lusaka')::date, \
            s.currency, ts.branch_ref, l.product_ref, sum(l.quantity), \
            sum(l.line_total_minor)::bigint \
     FROM retail.pos_sales s \
     JOIN retail.till_sessions ts \
       ON ts.organization_id = s.organization_id AND ts.id = s.till_session_id \
     JOIN retail.sale_lines l \
       ON l.organization_id = s.organization_id AND l.sale_id = s.id \
     WHERE s.id = ANY($1::uuid[]) AND s.state = 'completed' \
     GROUP BY 1, 2, 3, 4, 5 ORDER BY 1, 2, 3, 4, 5 \
     ON CONFLICT (organization_id, day, currency, branch_ref, product_ref) \
         DO UPDATE \
     SET quantity_sold = d.quantity_sold + excluded.quantity_sold, \
         sales_minor = d.sales_minor + excluded.sales_minor";

const RETURNS_BY_PRODUCT: &str = "INSERT INTO retail.daily_product_totals AS d \
       (organization_id, day, currency, branch_ref, product_ref, \
        quantity_returned, returns_minor) \
     SELECT r.organization_id, (r.authorized_at AT TIME ZONE 'Africa/Lusaka')::date, \
            r.currency, ts.branch_ref, l.product_ref, sum(rl.quantity), \
            sum(rl.amount_minor)::bigint \
     FROM retail.returns r \
     JOIN retail.pos_sales s \
       ON s.organization_id = r.organization_id AND s.id = r.sale_id \
     JOIN retail.till_sessions ts \
       ON ts.organization_id = s.organization_id AND ts.id = s.till_session_id \
     JOIN retail.return_lines rl \
       ON rl.organization_id = r.organization_id AND rl.return_id = r.id \
     JOIN retail.sale_lines l \
       ON l.organization_id = rl.organization_id AND l.sale_id = rl.sale_id \
      AND l.line_no = rl.line_no \
     WHERE r.id = ANY($1::uuid[]) \
     GROUP BY 1, 2, 3, 4, 5 ORDER BY 1, 2, 3, 4, 5 \
     ON CONFLICT (organization_id, day, currency, branch_ref, product_ref) \
         DO UPDATE \
     SET quantity_returned = d.quantity_returned + excluded.quantity_returned, \
         returns_minor = d.returns_minor + excluded.returns_minor";

/// Takes the organization's report lock exclusively until the transaction
/// ends, so an Owner's rebuild and the worker's counting take turns. `$1` is the
/// organization.
const REPORT_LOCK: &str =
    "SELECT pg_advisory_xact_lock(hashtextextended('report_totals:' || $1::text, 0))";

/// The same lock, taken **shared** and only if no rebuild holds it: the
/// worker's way in. Counters share it, so any number of workers count for one
/// organization at once (their totals and marks are row-level and idempotent);
/// only a rebuild, which takes it exclusively, makes them wait or retry.
const TRY_REPORT_LOCK: &str =
    "SELECT pg_try_advisory_xact_lock_shared(hashtextextended('report_totals:' || $1::text, 0))";

/// Marks `$2` (ids of kind `$1`) of organization `$3` as counted; the rows it
/// returns are the ones that were not counted already.
const MARK_COUNTED: &str = "INSERT INTO retail.report_counted \
       (organization_id, kind, item_id, counted_at) \
     SELECT $3::uuid, $1, x, clock_timestamp() \
     FROM unnest($2::uuid[]) AS x \
     ON CONFLICT DO NOTHING RETURNING item_id";

/// `count_in_reports`: a system command keyed by the event's id, so a
/// redelivery replays and nothing is added twice. An event naming no
/// completed sale, return or paid-out refund of the organization is an
/// error, never a stored refusal: it is retried, then dead-lettered, so a
/// missing figure is visible.
pub async fn count_in_reports(
    pool: &PgPool,
    organization_id: OrganizationId,
    event_id: Uuid,
    correlation_id: &str,
    counted: Counted,
) -> Result<Completed, CommandError> {
    let canonical = format!("{}\n{}", counted.target(), counted.id());
    let command = SystemCommand::new(
        "count_in_reports",
        event_id,
        Fingerprint::new(1, canonical.as_bytes()),
        correlation_id,
    );
    CommandTx::run_system(
        pool,
        organization_id,
        command,
        move |tx: &mut CommandTx<Retail>| {
            Box::pin(async move {
                let id = counted.id();
                let organization = tx.organization_id().as_uuid();
                // The worker delivers one event at a time for every
                // organization, so it never waits for a rebuild: the event goes
                // back to be tried again, and the others go on.
                let free: bool = tx
                    .fetch_scalar(
                        sqlx::query_scalar(TRY_REPORT_LOCK).bind(organization.to_string()),
                    )
                    .await?;
                if !free {
                    return Err(sqlx::Error::Protocol(
                        "report totals are being rebuilt; try again".into(),
                    ));
                }
                // A rebuild may have counted it already: then there is nothing
                // to add, and the event is done.
                let fresh: Vec<(Uuid,)> = tx
                    .fetch_all(
                        sqlx::query_as(MARK_COUNTED)
                            .bind(counted.kind())
                            .bind(vec![id])
                            .bind(organization),
                    )
                    .await?;
                if !fresh.is_empty() {
                    if tx
                        .execute(sqlx::query(counted.member_total()).bind(vec![id]))
                        .await?
                        == 0
                    {
                        return Err(sqlx::Error::RowNotFound);
                    }
                    if let Some(products) = counted.product_totals() {
                        tx.execute(sqlx::query(products).bind(vec![id])).await?;
                    }
                }
                Ok(Decision::Commit {
                    result: json!({ "counted": counted.target(), "id": id }),
                    audit: Audit::new("count_in_reports", counted.target(), id),
                    events: vec![],
                })
            })
        },
    )
    .await
}

/// `rebuild_report_totals` (POS-17; Mwapsam, 25 Dec 2026): permission
/// `report.rebuild` (Owner). Rewrites the report totals of one Africa/Lusaka
/// `day` of the organization from the completed sales, authorized returns,
/// paid-out refunds, paid Restaurant bills and their paid-out refunds, paid
/// Transit ticket sales and paid-out ticket refunds of that day themselves: the day's totals are set to zero
/// and everything of the day is counted again, in one transaction, while the
/// worker's counting for the organization steps aside. A day bounds the
/// work, which has to fit the transaction's time limit. Every item it counts
/// is marked, so an event that arrives later adds nothing. It repairs a
/// missed or a wrong total, and running it again changes nothing. At most one
/// rebuild a minute for an organization (`rebuild_too_soon`, stored). Audited,
/// sensitive; the answer holds the day and the numbers counted. A `day` that
/// isn't a real day is refused `invalid_request` before the transaction.
pub async fn rebuild_report_totals(
    pool: &PgPool,
    signed_in: &SignedIn,
    key: IdempotencyKey,
    correlation_id: &str,
    day: &str,
) -> Result<Completed, CommandError> {
    let day = ReportPeriod::parse(day, day)
        .ok_or(CommandError::Refused("invalid_request"))?
        .from();
    let command = Command::new(
        "rebuild_report_totals",
        key,
        Fingerprint::new(1, day.as_bytes()),
        correlation_id,
    )
    .sensitive();
    CommandTx::run_member(
        pool,
        signed_in,
        REBUILD,
        command,
        |tx: &mut CommandTx<Retail>| {
            let day = day.clone();
            Box::pin(async move {
                let organization = tx.organization_id().as_uuid();
                tx.execute(sqlx::query(REPORT_LOCK).bind(organization.to_string()))
                    .await?;
                let recently: bool = tx
                    .fetch_scalar(sqlx::query_scalar(
                        "SELECT EXISTS (SELECT 1 FROM retail.command_keys \
                         WHERE command_kind = 'rebuild_report_totals' \
                           AND outcome = 'succeeded' \
                           AND created_at > clock_timestamp() - interval '1 minute')",
                    ))
                    .await?;
                if recently {
                    return Ok(Decision::Refuse {
                        code: "rebuild_too_soon",
                    });
                }
                tx.execute(
                    sqlx::query(
                        "UPDATE retail.daily_member_totals SET sales_count = 0, sales_minor = 0, \
                           returns_count = 0, returns_minor = 0, refunds_count = 0, \
                           refunds_minor = 0, recorded_external_minor = 0, taxed_sales_minor = 0, \
                           tax_minor = 0, taxed_returns_minor = 0, returns_tax_minor = 0 \
                         WHERE day = $1::date",
                    )
                    .bind(&day),
                )
                .await?;
                tx.execute(
                    sqlx::query(
                        "UPDATE retail.daily_product_totals SET quantity_sold = 0, \
                           sales_minor = 0, quantity_returned = 0, returns_minor = 0 \
                         WHERE day = $1::date",
                    )
                    .bind(&day),
                )
                .await?;
                let mut counts = Vec::with_capacity(7);
                for (counted, ids_sql) in [
                    (Counted::Sale(Uuid::nil()), SALES_OF_DAY),
                    (Counted::Return(Uuid::nil()), RETURNS_OF_DAY),
                    (Counted::Refund(Uuid::nil()), REFUNDS_OF_DAY),
                    (Counted::Bill(Uuid::nil()), BILLS_OF_DAY),
                    (Counted::TicketSale(Uuid::nil()), TICKET_SALES_OF_DAY),
                    (Counted::TicketRefund(Uuid::nil()), TICKET_REFUNDS_OF_DAY),
                    (Counted::BillRefund(Uuid::nil()), BILL_REFUNDS_OF_DAY),
                ] {
                    let ids: Vec<(Uuid,)> =
                        tx.fetch_all(sqlx::query_as(ids_sql).bind(&day)).await?;
                    let ids: Vec<Uuid> = ids.into_iter().map(|(id,)| id).collect();
                    tx.execute(sqlx::query(counted.member_total()).bind(&ids))
                        .await?;
                    if let Some(products) = counted.product_totals() {
                        tx.execute(sqlx::query(products).bind(&ids)).await?;
                    }
                    tx.fetch_all(
                        sqlx::query_as::<_, (Uuid,)>(MARK_COUNTED)
                            .bind(counted.kind())
                            .bind(&ids)
                            .bind(organization),
                    )
                    .await?;
                    counts.push(ids.len());
                }
                Ok(Decision::Commit {
                    result: json!({ "rebuilt": {
                        "date": day,
                        "sales": counts[0], "returns": counts[1], "refunds": counts[2],
                        "bills": counts[3], "ticket_sales": counts[4],
                        "ticket_refunds": counts[5], "bill_refunds": counts[6],
                    } }),
                    audit: Audit::new("rebuild_report_totals", "report_totals", new_id()),
                    events: vec![],
                })
            })
        },
    )
    .await
}

/// The ids of what one Africa/Lusaka day (`$1`) holds, as the totals count
/// each on the day it was completed, authorized or paid out.
const SALES_OF_DAY: &str = "SELECT id FROM retail.pos_sales WHERE state = 'completed' \
       AND completed_at >= $1::date::timestamp AT TIME ZONE 'Africa/Lusaka' \
       AND completed_at < ($1::date + 1)::timestamp AT TIME ZONE 'Africa/Lusaka'";
const RETURNS_OF_DAY: &str = "SELECT id FROM retail.returns \
     WHERE authorized_at >= $1::date::timestamp AT TIME ZONE 'Africa/Lusaka' \
       AND authorized_at < ($1::date + 1)::timestamp AT TIME ZONE 'Africa/Lusaka'";
const BILLS_OF_DAY: &str = "SELECT id FROM retail.restaurant_bills WHERE status = 'paid' \
       AND completed_at >= $1::date::timestamp AT TIME ZONE 'Africa/Lusaka' \
       AND completed_at < ($1::date + 1)::timestamp AT TIME ZONE 'Africa/Lusaka'";
const TICKET_SALES_OF_DAY: &str = "SELECT id FROM retail.transit_ticket_sales \
     WHERE status = 'paid' \
       AND completed_at >= $1::date::timestamp AT TIME ZONE 'Africa/Lusaka' \
       AND completed_at < ($1::date + 1)::timestamp AT TIME ZONE 'Africa/Lusaka'";
const TICKET_REFUNDS_OF_DAY: &str = "SELECT id FROM retail.transit_ticket_refunds \
     WHERE state = 'executed' \
       AND executed_at >= $1::date::timestamp AT TIME ZONE 'Africa/Lusaka' \
       AND executed_at < ($1::date + 1)::timestamp AT TIME ZONE 'Africa/Lusaka'";
const BILL_REFUNDS_OF_DAY: &str = "SELECT id FROM retail.restaurant_bill_refunds \
     WHERE state = 'executed' \
       AND executed_at >= $1::date::timestamp AT TIME ZONE 'Africa/Lusaka' \
       AND executed_at < ($1::date + 1)::timestamp AT TIME ZONE 'Africa/Lusaka'";
const REFUNDS_OF_DAY: &str = "SELECT id FROM retail.cash_refunds WHERE state = 'executed' \
       AND executed_at >= $1::date::timestamp AT TIME ZONE 'Africa/Lusaka' \
       AND executed_at < ($1::date + 1)::timestamp AT TIME ZONE 'Africa/Lusaka'";

/// The sales report (`sale.read`): one row per day and currency with
/// anything on it, oldest first. At most a period's days, so not paged.
pub async fn sales_report(
    pool: &PgPool,
    signed_in: &SignedIn,
    period: ReportPeriod,
    branch: Option<Uuid>,
) -> Result<Vec<Value>, CommandError> {
    let mut tx = ReadTx::<Retail>::begin_member(pool, signed_in, Some(READ)).await?;
    known_branch(&mut tx, branch).await?;
    let rows: Vec<(String,)> = tx
        .fetch_all(
            sqlx::query_as(
                "SELECT json_build_object( \
                   'date', d.day::text, \
                   'currency', d.currency, \
                   'sales_count', sum(d.sales_count), \
                   'sales_minor', sum(d.sales_minor), \
                   'recorded_external_minor', sum(d.recorded_external_minor), \
                   'returns_count', sum(d.returns_count), \
                   'returns_minor', sum(d.returns_minor), \
                   'net_sales_minor', sum(d.sales_minor) - sum(d.returns_minor), \
                   'refunds_count', sum(d.refunds_count), \
                   'refunds_minor', sum(d.refunds_minor), \
                   'tax_minor', sum(d.tax_minor), \
                   'returns_tax_minor', sum(d.returns_tax_minor), \
                   'net_tax_minor', sum(d.tax_minor) - sum(d.returns_tax_minor), \
                   'untaxed_sales_minor', sum(d.sales_minor) - sum(d.taxed_sales_minor), \
                   'untaxed_returns_minor', sum(d.returns_minor) - sum(d.taxed_returns_minor) \
                 )::text \
                 FROM retail.daily_member_totals d \
                 WHERE d.day BETWEEN $1::date AND $2::date \
                   AND ($3::uuid IS NULL OR d.branch_ref = $3) \
                 GROUP BY d.day, d.currency \
                 HAVING sum(d.sales_count) + sum(d.returns_count) + sum(d.refunds_count) > 0 \
                 ORDER BY d.day, d.currency",
            )
            .bind(period.from())
            .bind(period.to())
            .bind(branch),
        )
        .await?;
    tx.finish().await?;
    rows.iter().map(|(text,)| value(text)).collect()
}

/// One page of a report by product or by cashier.
#[derive(Debug, serde::Serialize)]
pub struct ReportPage {
    pub rows: Vec<Value>,
    /// The last row's id when more follow; pass it as `after`.
    pub next_cursor: Option<Uuid>,
}

/// The products report (`sale.read`): each product sold or returned in the
/// period, most sales first, under its current name. The totals can move
/// between two pages of a period that includes today.
pub async fn products_report(
    pool: &PgPool,
    signed_in: &SignedIn,
    period: ReportPeriod,
    branch: Option<Uuid>,
    after: Option<Uuid>,
    limit: u16,
) -> Result<ReportPage, CommandError> {
    page(
        pool,
        signed_in,
        "WITH t AS ( \
           SELECT d.product_ref AS id, d.currency, sum(d.quantity_sold) AS quantity_sold, \
                  sum(d.sales_minor) AS sales, sum(d.quantity_returned) AS quantity_returned, \
                  sum(d.returns_minor) AS returns \
           FROM retail.daily_product_totals d \
           WHERE d.day BETWEEN $1::date AND $2::date \
             AND ($5::uuid IS NULL OR d.branch_ref = $5) GROUP BY 1, 2 \
           HAVING sum(d.quantity_sold) + sum(d.quantity_returned) > 0) \
         SELECT t.id, json_build_object( \
           'product_id', t.id, 'name', p.name, 'currency', t.currency, \
           'quantity_sold', t.quantity_sold, 'sales_minor', t.sales, \
           'quantity_returned', t.quantity_returned, 'returns_minor', t.returns, \
           'net_sales_minor', t.sales - t.returns)::text \
         FROM t JOIN retail.products p ON p.id = t.id \
         WHERE $3::uuid IS NULL OR (t.sales, t.id) < (SELECT c.sales, c.id FROM t c WHERE c.id = $3) \
         ORDER BY t.sales DESC, t.id DESC LIMIT $4",
        period,
        branch,
        after,
        limit,
    )
    .await
}

/// The cashiers report (`sale.read`): each member with a sale tendered, a
/// return recorded or a refund paid out in the period, most sales first, by
/// id only.
pub async fn cashiers_report(
    pool: &PgPool,
    signed_in: &SignedIn,
    period: ReportPeriod,
    branch: Option<Uuid>,
    after: Option<Uuid>,
    limit: u16,
) -> Result<ReportPage, CommandError> {
    page(
        pool,
        signed_in,
        "WITH t AS ( \
           SELECT d.user_ref AS id, d.currency, sum(d.sales_count) AS sales_count, \
                  sum(d.sales_minor) AS sales, sum(d.returns_count) AS returns_count, \
                  sum(d.returns_minor) AS returns, sum(d.refunds_count) AS refunds_count, \
                  sum(d.refunds_minor) AS refunds, \
                  sum(d.recorded_external_minor) AS recorded, \
                  sum(d.tax_minor) AS tax, sum(d.returns_tax_minor) AS returns_tax, \
                  sum(d.sales_minor) - sum(d.taxed_sales_minor) AS untaxed_sales, \
                  sum(d.returns_minor) - sum(d.taxed_returns_minor) AS untaxed_returns \
           FROM retail.daily_member_totals d \
           WHERE d.day BETWEEN $1::date AND $2::date \
             AND ($5::uuid IS NULL OR d.branch_ref = $5) GROUP BY 1, 2 \
           HAVING sum(d.sales_count) + sum(d.returns_count) + sum(d.refunds_count) > 0) \
         SELECT t.id, json_build_object( \
           'user_id', t.id, 'currency', t.currency, \
           'sales_count', t.sales_count, 'sales_minor', t.sales, \
           'returns_count', t.returns_count, 'returns_minor', t.returns, \
           'refunds_count', t.refunds_count, 'refunds_minor', t.refunds, \
           'recorded_external_minor', t.recorded, \
           'tax_minor', t.tax, 'returns_tax_minor', t.returns_tax, \
           'untaxed_sales_minor', t.untaxed_sales, \
           'untaxed_returns_minor', t.untaxed_returns)::text \
         FROM t \
         WHERE $3::uuid IS NULL OR (t.sales, t.id) < (SELECT c.sales, c.id FROM t c WHERE c.id = $3) \
         ORDER BY t.sales DESC, t.id DESC LIMIT $4",
        period,
        branch,
        after,
        limit,
    )
    .await
}

/// The offline sales of `$table` decided as `$decided` says, each with the day
/// it was decided.
/// `maker_user_id` is who it is taken to be made by, null when that isn't
/// clear; its branch is the one it was made in.
macro_rules! reviewed {
    ($table:literal, $kind:literal, $resolution:literal, $decided:literal) => {
        concat!(
            "SELECT h.sale_id, '",
            $kind,
            "' AS kind, h.till_id, h.till_session_ref, h.provisional_ref, h.made_at, \
               h.currency, h.payable_minor, h.reasons, h.status, h.reject_reason, \
               h.resolved_by_user_id, h.resolved_at, ",
            $resolution,
            " AS resolution, m.who AS maker, ",
            made_in_branch!("h.till_id", "m.who", "h.made_at", "h.till_session_ref"),
            " AS branch FROM ",
            $table,
            " h CROSS JOIN LATERAL (SELECT ",
            presumed_maker!(),
            " AS who) m \
             WHERE ",
            $decided,
            " AND (h.resolved_at AT TIME ZONE 'Africa/Lusaka')::date \
                   BETWEEN $1::date AND $2::date"
        )
    };
}

/// The rejected sales report (`sale.read`; slice 2f): every offline sale
/// rejected in the period, Retail's and Transit's, newest first. Its cash is in
/// no total, so the owner sees what was dropped, by whom and why.
pub async fn rejected_sales_report(
    pool: &PgPool,
    signed_in: &SignedIn,
    period: ReportPeriod,
    branch: Option<Uuid>,
    after: Option<Uuid>,
    limit: u16,
) -> Result<ReportPage, CommandError> {
    page(
        pool,
        signed_in,
        concat!(
            "WITH r AS (",
            reviewed!(
                "retail.held_sales",
                "sale",
                "h.resolution",
                "h.status = 'rejected'"
            ),
            " UNION ALL ",
            reviewed!(
                "retail.transit_held_ticket_sales",
                "ticket_sale",
                "NULL::text",
                "h.status = 'rejected'"
            ),
            ") SELECT r.sale_id, json_build_object( \
               'sale_id', r.sale_id, 'kind', r.kind, 'branch_id', r.branch, \
               'till_id', r.till_id, 'till_session_id', r.till_session_ref, \
               'provisional_reference', r.provisional_ref, \
               'made_at_ms', (extract(epoch FROM r.made_at) * 1000)::bigint, \
               'currency', r.currency, 'payable_minor', r.payable_minor, \
               'reasons', r.reasons, 'maker_user_id', r.maker, \
               'rejected_by_user_id', r.resolved_by_user_id, \
               'rejected_at', to_char(r.resolved_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'), \
               'reject_reason', r.reject_reason, 'resolution', r.resolution)::text \
             FROM r \
             WHERE ($3::uuid IS NULL OR r.sale_id < $3) \
               AND ($5::uuid IS NULL OR r.branch = $5) \
             ORDER BY r.sale_id DESC LIMIT $4"
        ),
        period,
        branch,
        after,
        limit,
    )
    .await
}

/// The self-reviewed sales report (`sale.read`): every held offline sale,
/// Retail's and Transit's, that the member who uploaded it also accepted or
/// rejected in the period, newest first. Only an organization's only active
/// member may ([`super::offline::sole_active_member`]), so the one who
/// uploaded it and the one who decided it being one person is the record.
pub async fn self_reviewed_sales_report(
    pool: &PgPool,
    signed_in: &SignedIn,
    period: ReportPeriod,
    branch: Option<Uuid>,
    after: Option<Uuid>,
    limit: u16,
) -> Result<ReportPage, CommandError> {
    page(
        pool,
        signed_in,
        concat!(
            "WITH r AS (",
            reviewed!(
                "retail.held_sales",
                "sale",
                "h.resolution",
                "h.status <> 'held' AND h.resolved_by_user_id = h.synced_by_user_id"
            ),
            " UNION ALL ",
            reviewed!(
                "retail.transit_held_ticket_sales",
                "ticket_sale",
                "NULL::text",
                "h.status <> 'held' AND h.resolved_by_user_id = h.synced_by_user_id"
            ),
            ") SELECT r.sale_id, json_build_object( \
               'sale_id', r.sale_id, 'kind', r.kind, 'branch_id', r.branch, \
               'till_id', r.till_id, 'till_session_id', r.till_session_ref, \
               'provisional_reference', r.provisional_ref, \
               'made_at_ms', (extract(epoch FROM r.made_at) * 1000)::bigint, \
               'currency', r.currency, 'payable_minor', r.payable_minor, \
               'reasons', r.reasons, 'outcome', r.status, \
               'reviewed_by_user_id', r.resolved_by_user_id, \
               'reviewed_at', to_char(r.resolved_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'), \
               'reject_reason', r.reject_reason, 'resolution', r.resolution)::text \
             FROM r \
             WHERE ($3::uuid IS NULL OR r.sale_id < $3) \
               AND ($5::uuid IS NULL OR r.branch = $5) \
             ORDER BY r.sale_id DESC LIMIT $4"
        ),
        period,
        branch,
        after,
        limit,
    )
    .await
}

/// Runs a paged report: `$1` and `$2` the period, `$3` the cursor (an unknown
/// one matches nothing), `$4` one row more than the page, to see if more
/// follow. ZMW is the only currency, so an id has one row; a second currency
/// needs it in the cursor.
async fn page(
    pool: &PgPool,
    signed_in: &SignedIn,
    query: &'static str,
    period: ReportPeriod,
    branch: Option<Uuid>,
    after: Option<Uuid>,
    limit: u16,
) -> Result<ReportPage, CommandError> {
    let mut tx = ReadTx::<Retail>::begin_member(pool, signed_in, Some(READ)).await?;
    known_branch(&mut tx, branch).await?;
    let mut found: Vec<(Uuid, String)> = tx
        .fetch_all(
            sqlx::query_as(query)
                .bind(period.from())
                .bind(period.to())
                .bind(after)
                .bind(i64::from(limit) + 1)
                .bind(branch),
        )
        .await?;
    tx.finish().await?;
    let more = found.len() > usize::from(limit);
    found.truncate(usize::from(limit));
    Ok(ReportPage {
        next_cursor: found.last().filter(|_| more).map(|(id, _)| *id),
        rows: found
            .iter()
            .map(|(_, text)| value(text))
            .collect::<Result<_, _>>()?,
    })
}

/// A branch named to read for must be one of the organization's (closed or
/// not), else `branch_not_found`: a typo or another organization's branch
/// must not read as an empty report.
pub(crate) async fn known_branch(
    tx: &mut ReadTx<Retail>,
    branch: Option<Uuid>,
) -> Result<(), CommandError> {
    let Some(branch) = branch else {
        return Ok(());
    };
    let found: Option<(Uuid,)> = tx
        .fetch_optional(
            sqlx::query_as("SELECT id FROM shared.branch_v1 WHERE id = $1").bind(branch),
        )
        .await?;
    found
        .map(|_| ())
        .ok_or(CommandError::Refused("branch_not_found"))
}

fn value(text: &str) -> Result<Value, CommandError> {
    serde_json::from_str(text).map_err(|e| CommandError::Database(sqlx::Error::Decode(Box::new(e))))
}
