//! Transit ticket refunds (04 §8.4; V2, decided by Mwapsam 27 Dec 2026):
//! cancelling a paid ticket before departure is an approved refund, in three
//! separately audited steps, as a cash refund.
//!
//! 1. `request_ticket_refund`: at any till of the organization
//!    (`refund.request`), for a valid ticket while its trip is scheduled. The
//!    refund is the ticket's fare, never past the cash its sale kept less the
//!    sale's other refunds that weren't rejected (the recorded part is
//!    refunded outside Scanpay, V25). It publishes `ticket_refund.requested`;
//!    workflow opens a `ticket_refund` approval, and its `approval.decided`
//!    reaches `record_ticket_refund_decision`.
//! 2. `record_ticket_refund_decision`: authorized or rejected, once.
//! 3. `execute_ticket_refund`: the opener of an open till session pays an
//!    authorized refund out while the trip is still scheduled, with a
//!    `refund_out` movement; the ticket is cancelled and its seat freed in
//!    the same transaction. Publishes `ticket_refund.executed`.
//!
//! Lock order (TX-6): the till session, then the trip, then the sale, then
//! the ticket or refund.

use scanpay_tx::{
    Audit, Cashier, Command, CommandError, CommandTx, Completed, Decision, Event, Fingerprint,
    ReadTx, SystemCommand, domain::Retail,
};
use scanpay_types::{IdempotencyKey, OrganizationId, Product, new_id};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use super::organization_product::{require_product, require_product_for_read};
use super::till_session::EXPECTED_CASH;
use super::{DecidedRefund, SaleReader};
use crate::domain::refund::{RefundState, payable_from};
use crate::domain::transit_ticket::{TicketStatus, check_may_refund, ticket_refund_amount};

/// Owner, Manager and Cashier ask for a refund at a till.
const REQUEST_REFUND: &str = "refund.request";
/// Paying out is operating the till.
const OPERATE: &str = "till.operate";
const READ: &str = "sale.read";

macro_rules! refund_json {
    () => {
        "SELECT json_build_object( \
           'refund_id', c.id, \
           'ticket_id', c.ticket_id, \
           'sale_id', c.sale_id, \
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
         FROM retail.transit_ticket_refunds c WHERE c.id = $1"
    };
}

fn parse(text: &str) -> Result<Value, sqlx::Error> {
    serde_json::from_str(text).map_err(|e| sqlx::Error::Decode(Box::new(e)))
}

fn refuse(code: &'static str) -> Result<Decision, sqlx::Error> {
    Ok(Decision::Refuse { code })
}

fn refund_state(text: &str) -> Result<RefundState, sqlx::Error> {
    RefundState::parse(text).ok_or_else(|| sqlx::Error::Protocol("unknown refund state".into()))
}

async fn shown(tx: &mut CommandTx<Retail>, refund: Uuid) -> Result<Value, sqlx::Error> {
    let text: String = tx
        .fetch_scalar(sqlx::query_scalar(refund_json!()).bind(refund))
        .await?;
    parse(&text)
}

/// Whether a refund of the ticket is requested or authorized (one that
/// stops it boarding).
pub(super) async fn refund_open(
    tx: &mut CommandTx<Retail>,
    ticket: Uuid,
) -> Result<bool, sqlx::Error> {
    let found: Option<(i32,)> = tx
        .fetch_optional(
            sqlx::query_as(
                "SELECT 1 FROM retail.transit_ticket_refunds \
                 WHERE ticket_id = $1 AND state IN ('requested', 'authorized')",
            )
            .bind(ticket),
        )
        .await?;
    Ok(found.is_some())
}

/// `request_ticket_refund`: at a till terminal, permission `refund.request`,
/// sensitive. Refusals stored: `product_not_enabled`, `ticket_not_found`
/// (also another organization's), `ticket_refund_pending` (one is requested
/// or authorized), `ticket_already_validated`, `ticket_not_valid` (unpaid,
/// voided or cancelled), `ticket_expired` (its trip has departed),
/// `exceeds_cash_paid` (no cash of the sale left to give back).
pub async fn request_ticket_refund(
    pool: &PgPool,
    cashier: &Cashier,
    key: IdempotencyKey,
    correlation_id: &str,
    ticket_id: Uuid,
) -> Result<Completed, CommandError> {
    let command = Command::new(
        "request_ticket_refund",
        key,
        Fingerprint::new(1, ticket_id.as_bytes()),
        correlation_id,
    )
    .sensitive()
    .target("transit_ticket", ticket_id);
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
                if let Some(refusal) = require_product(tx, Product::Transit).await? {
                    return Ok(refusal);
                }
                let found: Option<(Uuid, Uuid)> = tx
                    .fetch_optional(
                        sqlx::query_as(
                            "SELECT trip_id, sale_id FROM retail.transit_tickets WHERE id = $1",
                        )
                        .bind(ticket_id),
                    )
                    .await?;
                let Some((trip_id, sale_id)) = found else {
                    return refuse("ticket_not_found");
                };
                let (trip_status,): (String,) = tx
                    .fetch_optional(
                        sqlx::query_as(
                            "SELECT status FROM retail.transit_trips WHERE id = $1 FOR SHARE",
                        )
                        .bind(trip_id),
                    )
                    .await?
                    .ok_or_else(|| sqlx::Error::Protocol("a ticket's trip is missing".into()))?;
                // The sale's row is locked, so concurrent requests for its
                // tickets are counted in turn.
                tx.execute(
                    sqlx::query(
                        "SELECT 1 FROM retail.transit_ticket_sales WHERE id = $1 FOR UPDATE",
                    )
                    .bind(sale_id),
                )
                .await?;
                let (status, fare, currency): (String, i64, String) = tx
                    .fetch_optional(
                        sqlx::query_as(
                            "SELECT status, amount_minor, currency::text \
                             FROM retail.transit_tickets WHERE id = $1 FOR UPDATE",
                        )
                        .bind(ticket_id),
                    )
                    .await?
                    .ok_or_else(|| sqlx::Error::Protocol("a ticket vanished".into()))?;
                if refund_open(tx, ticket_id).await? {
                    return refuse("ticket_refund_pending");
                }
                let status = TicketStatus::parse(&status)
                    .map_err(|_| sqlx::Error::Protocol("a ticket has an unknown status".into()))?;
                if let Err(refusal) = check_may_refund(status, trip_status != "scheduled") {
                    return refuse(refusal.code());
                }
                let (kept, taken): (i64, i64) = tx
                    .fetch_optional(
                        sqlx::query_as(
                            "SELECT (SELECT coalesce(sum(d.amount_minor), 0)::bigint \
                                       FROM retail.transit_ticket_tenders d \
                                      WHERE d.sale_id = $1 AND d.origin = 'cash'), \
                                    (SELECT coalesce(sum(r.amount_minor), 0)::bigint \
                                       FROM retail.transit_ticket_refunds r \
                                      WHERE r.sale_id = $1 AND r.state <> 'rejected')",
                        )
                        .bind(sale_id),
                    )
                    .await?
                    .ok_or(sqlx::Error::RowNotFound)?;
                let amount = match ticket_refund_amount(fare, kept, taken) {
                    Ok(amount) => amount,
                    Err(refusal) => return refuse(refusal.code()),
                };
                let refund_id = new_id();
                tx.execute(
                    sqlx::query(
                        "INSERT INTO retail.transit_ticket_refunds (id, organization_id, \
                           ticket_id, sale_id, currency, amount_minor, requested_by_user_id, \
                           device_ref, cashier_session_ref, state, requested_at, version) \
                         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, 'requested', \
                           clock_timestamp(), 1)",
                    )
                    .bind(refund_id)
                    .bind(tx.organization_id().as_uuid())
                    .bind(ticket_id)
                    .bind(sale_id)
                    .bind(&currency)
                    .bind(amount)
                    .bind(user_id)
                    .bind(device)
                    .bind(cashier_session),
                )
                .await?;
                Ok(Decision::Commit {
                    result: shown(tx, refund_id).await?,
                    audit: Audit::new("request_ticket_refund", "transit_ticket_refund", refund_id),
                    events: vec![Event::new(
                        "ticket_refund.requested",
                        1,
                        "transit_ticket_refund",
                        refund_id,
                        1,
                        json!({
                            "refund_id": refund_id,
                            "ticket_id": ticket_id,
                            "sale_id": sale_id,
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

/// `record_ticket_refund_decision`: a system command keyed by the
/// `approval.decided` event's id (R4: the approval authorizes this one
/// refund, and retail rechecks it). A requested refund becomes authorized
/// or rejected. Stored refusals: `refund_not_found`, `refund_not_requested`.
pub async fn record_ticket_refund_decision(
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
        "record_ticket_refund_decision",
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
                            "SELECT state FROM retail.transit_ticket_refunds \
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
                        "UPDATE retail.transit_ticket_refunds SET state = $2, approval_ref = $3, \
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
                    audit: Audit::new(
                        "record_ticket_refund_decision",
                        "transit_ticket_refund",
                        decided.refund_id,
                    ),
                    events: vec![],
                })
            })
        },
    )
    .await
}

/// `execute_ticket_refund`: at a till terminal, permission `till.operate`,
/// sensitive, by the opener of the till's open session. Refusals stored:
/// `product_not_enabled`, `refund_not_found` (also another organization's),
/// `refund_not_authorized` (requested, rejected or already paid out),
/// `session_closed`, `not_permitted` (someone else opened the session),
/// `trip_departed`, `trip_cancelled`, `insufficient_cash`. Records a
/// `refund_out` movement of the refund's amount in that session, and cancels
/// the ticket. Publishes `ticket_refund.executed`.
pub async fn execute_ticket_refund(
    pool: &PgPool,
    cashier: &Cashier,
    key: IdempotencyKey,
    correlation_id: &str,
    refund_id: Uuid,
) -> Result<Completed, CommandError> {
    let command = Command::new(
        "execute_ticket_refund",
        key,
        Fingerprint::new(1, refund_id.as_bytes()),
        correlation_id,
    )
    .sensitive()
    .target("transit_ticket_refund", refund_id);
    let (device_till, user_id) = (cashier.till_id(), cashier.user_id());
    CommandTx::run_pos(
        pool,
        cashier,
        OPERATE,
        command,
        move |tx: &mut CommandTx<Retail>| {
            Box::pin(async move {
                if let Some(refusal) = require_product(tx, Product::Transit).await? {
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
                let found: Option<(Uuid, Uuid)> = tx
                    .fetch_optional(
                        sqlx::query_as(
                            "SELECT c.ticket_id, k.trip_id FROM retail.transit_ticket_refunds c \
                             JOIN retail.transit_tickets k \
                               ON k.organization_id = c.organization_id AND k.id = c.ticket_id \
                             WHERE c.id = $1",
                        )
                        .bind(refund_id),
                    )
                    .await?;
                let Some((ticket_id, trip_id)) = found else {
                    return refuse("refund_not_found");
                };
                let (trip_status,): (String,) = tx
                    .fetch_optional(
                        sqlx::query_as(
                            "SELECT status FROM retail.transit_trips WHERE id = $1 FOR SHARE",
                        )
                        .bind(trip_id),
                    )
                    .await?
                    .ok_or_else(|| sqlx::Error::Protocol("a ticket's trip is missing".into()))?;
                let (state, amount, currency, version): (String, i64, String, i32) = tx
                    .fetch_optional(
                        sqlx::query_as(
                            "SELECT state, amount_minor, currency::text, version \
                             FROM retail.transit_ticket_refunds WHERE id = $1 FOR UPDATE",
                        )
                        .bind(refund_id),
                    )
                    .await?
                    .ok_or_else(|| sqlx::Error::Protocol("a refund vanished".into()))?;
                if let Err(e) = refund_state(&state)?.execute() {
                    return refuse(e.code());
                }
                let Some((session_id, opener)) = session else {
                    return refuse("session_closed");
                };
                if opener != user_id {
                    return refuse("not_permitted");
                }
                match trip_status.as_str() {
                    "scheduled" => {}
                    "departed" => return refuse("trip_departed"),
                    _ => return refuse("trip_cancelled"),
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
                        "UPDATE retail.transit_ticket_refunds SET state = 'executed', \
                         executed_by_user_id = $2, executed_at = clock_timestamp(), \
                         till_session_id = $3, version = version + 1 WHERE id = $1",
                    )
                    .bind(refund_id)
                    .bind(user_id)
                    .bind(session_id),
                )
                .await?;
                tx.execute(
                    sqlx::query(
                        "UPDATE retail.transit_tickets SET status = 'cancelled', \
                         version = version + 1 WHERE id = $1",
                    )
                    .bind(ticket_id),
                )
                .await?;
                Ok(Decision::Commit {
                    result: shown(tx, refund_id).await?,
                    audit: Audit::new("execute_ticket_refund", "transit_ticket_refund", refund_id),
                    events: vec![Event::new(
                        "ticket_refund.executed",
                        1,
                        "transit_ticket_refund",
                        refund_id,
                        i64::from(version) + 1,
                        json!({
                            "refund_id": refund_id,
                            "ticket_id": ticket_id,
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

/// A ticket refund of the session organization, as
/// [`request_ticket_refund`] returns it: a member needs `sale.read`; a
/// terminal needs `refund.request`. Refused `product_not_enabled` outside
/// Transit.
pub async fn read_ticket_refund(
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
    require_product_for_read(&mut tx, Product::Transit).await?;
    let text: Option<(String,)> = tx
        .fetch_optional(sqlx::query_as(refund_json!()).bind(refund_id))
        .await?;
    tx.finish().await?;
    text.map(|(text,)| parse(&text))
        .transpose()
        .map_err(CommandError::Database)
}
