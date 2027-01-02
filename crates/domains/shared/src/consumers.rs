//! shared's event consumers (decided by Mwapsam 19 Dec 2026). The worker's
//! dispatcher calls them; each runs one system command keyed by the event's
//! id, so a redelivery replays.

use scanpay_tx::{CommandError, Completed, ConsumeError, ConsumerFuture, OutboxEvent, Outcome};
use sqlx::PgPool;
use tracing::info;
use uuid::Uuid;

use crate::db::{cashier, owner_action};

/// organization's `membership.status_changed` and `membership.role_changed`
/// v1: the member's cashier sessions end unless they are still an active
/// member who operates tills. Access is read when the event is consumed, not
/// from the payload, so a late or out-of-order delivery can't end the
/// sessions of someone whose access came back; POS commands already refuse
/// them meanwhile, because every one checks the membership.
pub fn membership_changed<'a>(pool: &'a PgPool, event: &'a OutboxEvent) -> ConsumerFuture<'a> {
    Box::pin(async move {
        let user = event
            .payload
            .get("user_id")
            .and_then(|v| v.as_str())
            .and_then(|s| s.parse::<Uuid>().ok())
            .filter(|id| !id.is_nil())
            .ok_or(ConsumeError::Malformed)?;
        let organization = event.organization_id.ok_or(ConsumeError::Malformed)?;
        let result = cashier::end_sessions_without_till_access(
            pool,
            organization,
            event.event_id,
            user,
            &event.correlation_id,
        )
        .await;
        finish(event, "end_member_cashier_sessions", result)
    })
}

/// organization's `owner_action.ended` v1 (slice S): a suspension or removal
/// staff approved was carried out, or lapsed because the Owners had changed.
pub fn owner_action_ended<'a>(pool: &'a PgPool, event: &'a OutboxEvent) -> ConsumerFuture<'a> {
    Box::pin(async move {
        let payload = &event.payload;
        let action = payload
            .get("owner_action_id")
            .and_then(|v| v.as_str())
            .and_then(|s| s.parse::<Uuid>().ok())
            .filter(|id| !id.is_nil())
            .ok_or(ConsumeError::Malformed)?;
        let lapse_reason = match payload.get("lapse_reason") {
            None | Some(serde_json::Value::Null) => None,
            Some(reason) => Some(reason.as_str().ok_or(ConsumeError::Malformed)?.to_owned()),
        };
        let organization = event.organization_id.ok_or(ConsumeError::Malformed)?;
        let result = owner_action::end_owner_action(
            pool,
            organization,
            event.event_id,
            &event.correlation_id,
            action,
            lapse_reason,
        )
        .await;
        finish(event, "end_owner_action", result)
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
            let outcome = match &completed.outcome {
                Outcome::Succeeded(_) => "succeeded",
                Outcome::Refused(_) => "refused",
            };
            info!(
                command_key = %event.event_id,
                organization_id = %event.organization_id.map(|o| o.to_string()).unwrap_or_default(),
                outcome,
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
