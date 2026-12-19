//! shared's event consumers (decided by Mwapsam 19 Dec 2026). The worker's
//! dispatcher calls them; each runs one system command keyed by the event's
//! id, so a redelivery replays.

use scanpay_tx::{CommandError, ConsumeError, ConsumerFuture, OutboxEvent, Outcome};
use sqlx::PgPool;
use tracing::info;
use uuid::Uuid;

use crate::db::cashier;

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
        match cashier::end_sessions_without_till_access(
            pool,
            organization,
            event.event_id,
            user,
            &event.correlation_id,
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
                    "end_member_cashier_sessions"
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
