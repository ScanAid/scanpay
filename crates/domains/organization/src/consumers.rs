//! organization's event consumers (Organization 0.4 §6.3). The worker's
//! dispatcher calls them; each runs one command and deduplicates through that
//! command's key, which is the event's id (decided 18 Dec 2026).

use scanpay_tx::{CommandError, ConsumeError, ConsumerFuture, OutboxEvent, Outcome};
use sqlx::PgPool;
use tracing::info;

use crate::{db, domain::OrganizationCreated};

/// `organization.created` v1 (CR-3): the founder becomes the active Owner.
/// A redelivery replays the stored outcome, and `already_founded` is a final
/// answer, not a failure.
pub fn organization_created<'a>(pool: &'a PgPool, event: &'a OutboxEvent) -> ConsumerFuture<'a> {
    Box::pin(async move {
        let created =
            OrganizationCreated::from_event(event.event_id, &event.payload, &event.correlation_id)
                .map_err(|_| ConsumeError::Malformed)?;
        if event.organization_id != Some(created.organization_id()) {
            return Err(ConsumeError::Malformed);
        }
        match db::activate_founding_membership(pool, &created).await {
            Ok(completed) => {
                match &completed.outcome {
                    Outcome::Succeeded(_) => info!(
                        command_key = %event.event_id,
                        aggregate_id = %created.organization_id(),
                        organization_id = %created.organization_id(),
                        outcome = "succeeded",
                        replayed = completed.replayed,
                        "activate_founding_membership"
                    ),
                    Outcome::Refused(code) => info!(
                        command_key = %event.event_id,
                        aggregate_id = %created.organization_id(),
                        organization_id = %created.organization_id(),
                        outcome = "refused",
                        refusal = %code,
                        replayed = completed.replayed,
                        "activate_founding_membership"
                    ),
                }
                Ok(())
            }
            // The same event id with a different payload: retrying can't fix it.
            Err(CommandError::IdempotencyConflict) => Err(ConsumeError::Malformed),
            Err(CommandError::Database(err)) => Err(ConsumeError::Retryable(
                err.as_database_error()
                    .and_then(|e| e.code())
                    .map_or_else(|| "database".to_owned(), |c| c.into_owned()),
            )),
            // A system command is never authenticated or authorized.
            Err(CommandError::Unauthenticated | CommandError::Refused(_)) => {
                Err(ConsumeError::Retryable("unexpected_refusal".to_owned()))
            }
        }
    })
}
