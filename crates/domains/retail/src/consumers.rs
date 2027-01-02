//! retail's event consumers (decided by Mwapsam 19 Dec 2026). The worker's
//! dispatcher calls them; each runs one system command keyed by the event's
//! id, so a redelivery replays.

use scanpay_tx::{CommandError, Completed, ConsumeError, ConsumerFuture, OutboxEvent, Outcome};
use serde_json::Value;
use sqlx::PgPool;
use tracing::info;
use uuid::Uuid;

use crate::db::{
    self, ApprovedVariance, Counted, DecidedRefund, close_approved_variance,
    record_bill_refund_decision, record_refund_decision, record_ticket_refund_decision,
};

fn uuid_field(payload: &Value, name: &str) -> Result<Uuid, ConsumeError> {
    payload
        .get(name)
        .and_then(Value::as_str)
        .and_then(|s| s.parse::<Uuid>().ok())
        .filter(|id| !id.is_nil())
        .ok_or(ConsumeError::Malformed)
}

/// Logs a system command's outcome and maps its errors for the dispatcher.
fn finish(
    event: &OutboxEvent,
    aggregate_id: Uuid,
    command: &'static str,
    result: Result<Completed, CommandError>,
) -> Result<(), ConsumeError> {
    match result {
        Ok(completed) => {
            let (outcome, refusal) = match &completed.outcome {
                Outcome::Succeeded(_) => ("succeeded", None),
                Outcome::Refused(code) => ("refused", Some(code.as_str())),
            };
            info!(
                command_key = %event.event_id,
                aggregate_id = %aggregate_id,
                organization_id = %event.organization_id.map(|o| o.to_string()).unwrap_or_default(),
                outcome,
                refusal,
                replayed = completed.replayed,
                command
            );
            Ok(())
        }
        Err(CommandError::IdempotencyConflict) => Err(ConsumeError::Malformed),
        Err(CommandError::Database(err)) => Err(ConsumeError::Retryable(
            err.as_database_error()
                .and_then(|e| e.code())
                .map_or_else(|| "database".to_owned(), |c| c.into_owned()),
        )),
        Err(CommandError::Unauthenticated | CommandError::Refused(_)) => {
            Err(ConsumeError::Retryable("unexpected_refusal".to_owned()))
        }
    }
}

/// workflow's `approval.decided` v1. An approved `till_variance` closes the
/// till session if the approved count is still its latest; a decided
/// `cash_refund` authorizes or rejects the refund (POS-15), and a decided
/// `ticket_refund` the Transit ticket's refund (V2), and a decided
/// `bill_refund` the Restaurant bill's (V5). A rejected
/// variance, or another kind of approval, asks nothing of retail.
pub fn approval_decided<'a>(pool: &'a PgPool, event: &'a OutboxEvent) -> ConsumerFuture<'a> {
    Box::pin(async move {
        let payload = &event.payload;
        let kind = payload.get("kind").and_then(Value::as_str);
        let status = payload.get("status").and_then(Value::as_str);
        match (kind, status) {
            (Some("till_variance"), Some("approved")) => {
                let organization = event.organization_id.ok_or(ConsumeError::Malformed)?;
                let approved = ApprovedVariance {
                    approval_id: uuid_field(payload, "approval_id")?,
                    till_session_id: uuid_field(payload, "subject_id")?,
                    count_id: uuid_field(payload, "subject_ref")?,
                    approver_user_id: uuid_field(payload, "decided_by_user_id")?,
                };
                let result = close_approved_variance(
                    pool,
                    organization,
                    event.event_id,
                    &event.correlation_id,
                    approved,
                )
                .await;
                finish(
                    event,
                    approved.till_session_id,
                    "close_approved_variance",
                    result,
                )
            }
            (Some("cash_refund"), Some(status @ ("approved" | "rejected"))) => {
                let organization = event.organization_id.ok_or(ConsumeError::Malformed)?;
                let decided = DecidedRefund {
                    approval_id: uuid_field(payload, "approval_id")?,
                    refund_id: uuid_field(payload, "subject_id")?,
                    approved: status == "approved",
                    approver_user_id: uuid_field(payload, "decided_by_user_id")?,
                };
                let result = record_refund_decision(
                    pool,
                    organization,
                    event.event_id,
                    &event.correlation_id,
                    decided,
                )
                .await;
                finish(event, decided.refund_id, "record_refund_decision", result)
            }
            (Some("ticket_refund"), Some(status @ ("approved" | "rejected"))) => {
                let organization = event.organization_id.ok_or(ConsumeError::Malformed)?;
                let decided = DecidedRefund {
                    approval_id: uuid_field(payload, "approval_id")?,
                    refund_id: uuid_field(payload, "subject_id")?,
                    approved: status == "approved",
                    approver_user_id: uuid_field(payload, "decided_by_user_id")?,
                };
                let result = record_ticket_refund_decision(
                    pool,
                    organization,
                    event.event_id,
                    &event.correlation_id,
                    decided,
                )
                .await;
                finish(
                    event,
                    decided.refund_id,
                    "record_ticket_refund_decision",
                    result,
                )
            }
            (Some("bill_refund"), Some(status @ ("approved" | "rejected"))) => {
                let organization = event.organization_id.ok_or(ConsumeError::Malformed)?;
                let decided = DecidedRefund {
                    approval_id: uuid_field(payload, "approval_id")?,
                    refund_id: uuid_field(payload, "subject_id")?,
                    approved: status == "approved",
                    approver_user_id: uuid_field(payload, "decided_by_user_id")?,
                };
                let result = record_bill_refund_decision(
                    pool,
                    organization,
                    event.event_id,
                    &event.correlation_id,
                    decided,
                )
                .await;
                finish(
                    event,
                    decided.refund_id,
                    "record_bill_refund_decision",
                    result,
                )
            }
            (Some(_), Some(_)) => Ok(()),
            _ => Err(ConsumeError::Malformed),
        }
    })
}

/// `pos_sale.completed` v1, `return.authorized` v1, `cash_refund.executed`
/// v1, `restaurant_bill.completed` v1, `transit_ticket_sale.completed` v1,
/// `ticket_refund.executed` v1 and `bill_refund.executed` v1: retail's own
/// events, added once each to the daily report totals (POS-17; a paid bill or
/// ticket sale as a sale, a paid-out ticket refund as a refund, a paid-out
/// bill refund as a return and a refund; V5, V2).
pub fn count_in_reports<'a>(pool: &'a PgPool, event: &'a OutboxEvent) -> ConsumerFuture<'a> {
    Box::pin(async move {
        let organization = event.organization_id.ok_or(ConsumeError::Malformed)?;
        let counted = match event.event_type.as_str() {
            "pos_sale.completed" => Counted::Sale(uuid_field(&event.payload, "sale_id")?),
            "return.authorized" => Counted::Return(uuid_field(&event.payload, "return_id")?),
            "cash_refund.executed" => Counted::Refund(uuid_field(&event.payload, "refund_id")?),
            "restaurant_bill.completed" => Counted::Bill(uuid_field(&event.payload, "bill_id")?),
            "transit_ticket_sale.completed" => {
                Counted::TicketSale(uuid_field(&event.payload, "sale_id")?)
            }
            "ticket_refund.executed" => {
                Counted::TicketRefund(uuid_field(&event.payload, "refund_id")?)
            }
            "bill_refund.executed" => Counted::BillRefund(uuid_field(&event.payload, "refund_id")?),
            _ => return Err(ConsumeError::Malformed),
        };
        let result = db::count_in_reports(
            pool,
            organization,
            event.event_id,
            &event.correlation_id,
            counted,
        )
        .await;
        finish(event, counted.id(), "count_in_reports", result)
    })
}
