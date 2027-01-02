//! workflow's event consumers (decided by Mwapsam 19 Dec 2026). The worker's
//! dispatcher calls them; each runs one system command keyed by the event's
//! id, so a redelivery replays.

use scanpay_tx::{CommandError, Completed, ConsumeError, ConsumerFuture, OutboxEvent, Outcome};
use serde_json::Value;
use sqlx::PgPool;
use tracing::info;
use uuid::Uuid;

use crate::db::approval::{self, HeldVariance, RequestedRefund, RequestedRoleChange};

fn uuid_field(payload: &Value, name: &str) -> Result<Uuid, ConsumeError> {
    payload
        .get(name)
        .and_then(Value::as_str)
        .and_then(|s| s.parse::<Uuid>().ok())
        .filter(|id| !id.is_nil())
        .ok_or(ConsumeError::Malformed)
}

fn held(payload: &Value) -> Result<HeldVariance, ConsumeError> {
    let currency = payload
        .get("currency")
        .and_then(Value::as_str)
        .filter(|c| c.len() == 3 && c.bytes().all(|b| b.is_ascii_uppercase()))
        .ok_or(ConsumeError::Malformed)?
        .to_owned();
    let variance_minor = payload
        .get("variance_minor")
        .and_then(Value::as_i64)
        .filter(|v| *v != 0)
        .ok_or(ConsumeError::Malformed)?;
    Ok(HeldVariance {
        till_session_id: uuid_field(payload, "till_session_id")?,
        count_id: uuid_field(payload, "count_id")?,
        currency,
        variance_minor,
        counted_by_user_id: uuid_field(payload, "counted_by_user_id")?,
        // Absent from an ordinary count, and from events before slice 2c.
        till_disconnected: match payload.get("till_disconnected") {
            None => false,
            Some(value) => value.as_bool().ok_or(ConsumeError::Malformed)?,
        },
    })
}

/// Logs a system command's outcome and maps its errors for the dispatcher.
fn finish(
    event: &OutboxEvent,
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

/// retail's `till_session.variance_held` v1: opens the approval request for
/// that count, superseding the session's earlier pending one.
pub fn till_session_variance_held<'a>(
    pool: &'a PgPool,
    event: &'a OutboxEvent,
) -> ConsumerFuture<'a> {
    Box::pin(async move {
        let held = held(&event.payload)?;
        let organization = event.organization_id.ok_or(ConsumeError::Malformed)?;
        let result = approval::request_variance_approval(
            pool,
            organization,
            event.event_id,
            &event.correlation_id,
            held,
        )
        .await;
        finish(event, "request_variance_approval", result)
    })
}

/// retail's `till_session.variance_cleared` v1: a later count of the session
/// matched and closed it, so its pending request ends (`superseded`).
pub fn till_session_variance_cleared<'a>(
    pool: &'a PgPool,
    event: &'a OutboxEvent,
) -> ConsumerFuture<'a> {
    Box::pin(async move {
        let session = uuid_field(&event.payload, "till_session_id")?;
        let count = uuid_field(&event.payload, "count_id")?;
        let organization = event.organization_id.ok_or(ConsumeError::Malformed)?;
        let result = approval::supersede_variance_approval(
            pool,
            organization,
            event.event_id,
            &event.correlation_id,
            session,
            count,
        )
        .await;
        finish(event, "supersede_variance_approval", result)
    })
}

/// A refund request's payload, as retail publishes `cash_refund.requested`,
/// `ticket_refund.requested` and `bill_refund.requested` v1.
fn requested_refund(payload: &Value) -> Result<RequestedRefund, ConsumeError> {
    let currency = payload
        .get("currency")
        .and_then(Value::as_str)
        .filter(|c| c.len() == 3 && c.bytes().all(|b| b.is_ascii_uppercase()))
        .ok_or(ConsumeError::Malformed)?
        .to_owned();
    let amount_minor = payload
        .get("amount_minor")
        .and_then(Value::as_i64)
        .filter(|a| *a > 0)
        .ok_or(ConsumeError::Malformed)?;
    Ok(RequestedRefund {
        refund_id: uuid_field(payload, "refund_id")?,
        currency,
        amount_minor,
        requested_by_user_id: uuid_field(payload, "requested_by_user_id")?,
    })
}

/// retail's `cash_refund.requested` v1: opens the refund's approval request
/// (POS-15).
pub fn cash_refund_requested<'a>(pool: &'a PgPool, event: &'a OutboxEvent) -> ConsumerFuture<'a> {
    Box::pin(async move {
        let refund = requested_refund(&event.payload)?;
        let organization = event.organization_id.ok_or(ConsumeError::Malformed)?;
        let result = approval::request_refund_approval(
            pool,
            organization,
            event.event_id,
            &event.correlation_id,
            refund,
        )
        .await;
        finish(event, "request_refund_approval", result)
    })
}

/// retail's `ticket_refund.requested` v1: opens a Transit ticket refund's
/// approval request (V2).
pub fn ticket_refund_requested<'a>(pool: &'a PgPool, event: &'a OutboxEvent) -> ConsumerFuture<'a> {
    Box::pin(async move {
        let refund = requested_refund(&event.payload)?;
        let organization = event.organization_id.ok_or(ConsumeError::Malformed)?;
        let result = approval::request_ticket_refund_approval(
            pool,
            organization,
            event.event_id,
            &event.correlation_id,
            refund,
        )
        .await;
        finish(event, "request_ticket_refund_approval", result)
    })
}

/// retail's `bill_refund.requested` v1: opens a Restaurant bill refund's
/// approval request (V5).
pub fn bill_refund_requested<'a>(pool: &'a PgPool, event: &'a OutboxEvent) -> ConsumerFuture<'a> {
    Box::pin(async move {
        let refund = requested_refund(&event.payload)?;
        let organization = event.organization_id.ok_or(ConsumeError::Malformed)?;
        let result = approval::request_bill_refund_approval(
            pool,
            organization,
            event.event_id,
            &event.correlation_id,
            refund,
        )
        .await;
        finish(event, "request_bill_refund_approval", result)
    })
}

/// organization's `role_change.requested` v1: opens the request's
/// `member_role_change` approval for an independent Owner (TEAM-05).
pub fn role_change_requested<'a>(pool: &'a PgPool, event: &'a OutboxEvent) -> ConsumerFuture<'a> {
    Box::pin(async move {
        let payload = &event.payload;
        let subject_user_id = match payload.get("subject_user_id") {
            None | Some(Value::Null) => None,
            Some(_) => Some(uuid_field(payload, "subject_user_id")?),
        };
        let requested = RequestedRoleChange {
            request_id: uuid_field(payload, "request_id")?,
            requested_by_user_id: uuid_field(payload, "requested_by_user_id")?,
            subject_user_id,
            ends_membership: matches!(
                payload.get("kind").and_then(Value::as_str),
                Some("suspend" | "remove")
            ),
            requested_at: payload
                .get("requested_at")
                .and_then(Value::as_str)
                .map(str::to_owned),
        };
        let organization = event.organization_id.ok_or(ConsumeError::Malformed)?;
        let result = approval::request_role_change_approval(
            pool,
            organization,
            event.event_id,
            &event.correlation_id,
            requested,
        )
        .await;
        finish(event, "request_role_change_approval", result)
    })
}

/// organization's `role_change.withdrawn` and `role_change.expired` v1: the
/// request's pending approval ends (`superseded`).
pub fn role_change_withdrawn<'a>(pool: &'a PgPool, event: &'a OutboxEvent) -> ConsumerFuture<'a> {
    Box::pin(async move {
        let request = uuid_field(&event.payload, "request_id")?;
        let organization = event.organization_id.ok_or(ConsumeError::Malformed)?;
        let result = approval::supersede_role_change_approval(
            pool,
            organization,
            event.event_id,
            &event.correlation_id,
            request,
        )
        .await;
        finish(event, "supersede_role_change_approval", result)
    })
}
