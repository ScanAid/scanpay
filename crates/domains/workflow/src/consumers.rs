//! workflow's event consumers (decided by Mwapsam 19 Dec 2026). The worker's
//! dispatcher calls them; each runs one system command keyed by the event's
//! id, so a redelivery replays.

use scanpay_tx::{CommandError, ConsumeError, ConsumerFuture, OutboxEvent, Outcome};
use serde_json::Value;
use sqlx::PgPool;
use tracing::info;
use uuid::Uuid;

use crate::db::approval::{self, HeldVariance};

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
    })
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
        match approval::request_variance_approval(
            pool,
            organization,
            event.event_id,
            &event.correlation_id,
            held,
        )
        .await
        {
            Ok(completed) => {
                let outcome = match &completed.outcome {
                    Outcome::Succeeded(_) => "succeeded",
                    Outcome::Refused(_) => "refused",
                };
                info!(
                    command_key = %event.event_id,
                    organization_id = %organization,
                    outcome,
                    replayed = completed.replayed,
                    "request_variance_approval"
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
