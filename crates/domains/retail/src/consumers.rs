//! retail's event consumers (decided by Mwapsam 19 Dec 2026). The worker's
//! dispatcher calls them; each runs one system command keyed by the event's
//! id, so a redelivery replays.

use scanpay_tx::{CommandError, ConsumeError, ConsumerFuture, OutboxEvent, Outcome};
use serde_json::Value;
use sqlx::PgPool;
use tracing::info;
use uuid::Uuid;

use crate::db::{ApprovedVariance, close_approved_variance};

fn uuid_field(payload: &Value, name: &str) -> Result<Uuid, ConsumeError> {
    payload
        .get(name)
        .and_then(Value::as_str)
        .and_then(|s| s.parse::<Uuid>().ok())
        .filter(|id| !id.is_nil())
        .ok_or(ConsumeError::Malformed)
}

/// workflow's `approval.decided` v1. An approved `till_variance` closes the
/// till session if the approved count is still its latest; a rejection, or
/// another kind of approval, asks nothing of retail.
pub fn approval_decided<'a>(pool: &'a PgPool, event: &'a OutboxEvent) -> ConsumerFuture<'a> {
    Box::pin(async move {
        let payload = &event.payload;
        let kind = payload.get("kind").and_then(Value::as_str);
        let status = payload.get("status").and_then(Value::as_str);
        match (kind, status) {
            (Some("till_variance"), Some("approved")) => {}
            (Some(_), Some(_)) => return Ok(()),
            _ => return Err(ConsumeError::Malformed),
        }
        let approved = ApprovedVariance {
            approval_id: uuid_field(payload, "approval_id")?,
            till_session_id: uuid_field(payload, "subject_id")?,
            count_id: uuid_field(payload, "subject_ref")?,
            approver_user_id: uuid_field(payload, "decided_by_user_id")?,
        };
        let organization = event.organization_id.ok_or(ConsumeError::Malformed)?;
        match close_approved_variance(
            pool,
            organization,
            event.event_id,
            &event.correlation_id,
            approved,
        )
        .await
        {
            Ok(completed) => {
                let (outcome, refusal) = match &completed.outcome {
                    Outcome::Succeeded(_) => ("succeeded", None),
                    Outcome::Refused(code) => ("refused", Some(code.as_str())),
                };
                info!(
                    command_key = %event.event_id,
                    aggregate_id = %approved.till_session_id,
                    organization_id = %organization,
                    outcome,
                    refusal,
                    replayed = completed.replayed,
                    "close_approved_variance"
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
    })
}
