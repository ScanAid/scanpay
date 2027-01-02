//! organization's event consumers (Organization 0.4 §6.3). The worker's
//! dispatcher calls them; each runs one command and deduplicates through that
//! command's key, which is the event's id (decided 18 Dec 2026).

use scanpay_tx::{CommandError, Completed, ConsumeError, ConsumerFuture, OutboxEvent, Outcome};
use serde_json::Value;
use sqlx::PgPool;
use tracing::info;
use uuid::Uuid;

use crate::{
    db::{
        self,
        team::{OwnerActionApproved, RoleChangeDecision},
    },
    domain::OrganizationCreated,
};

/// `organization.created` v1 (CR-3), written before ScanPay registered
/// businesses: the founder becomes the active Owner. A redelivery replays
/// the stored outcome, and `already_founded` is a final answer, not a
/// failure.
pub fn organization_created<'a>(pool: &'a PgPool, event: &'a OutboxEvent) -> ConsumerFuture<'a> {
    found(pool, event)
}

/// shared's `founding_claim.accepted` v1 (decided by Mwapsam 27 Dec 2026:
/// ScanPay registers businesses): the owner who accepted the claim becomes
/// the founding Owner, with the product registered. Its payload carries the
/// same `organization_id`, `founding_user_id` and `product`, and the
/// command is keyed by this event's id, as for `organization.created` v1.
pub fn founding_claim_accepted<'a>(pool: &'a PgPool, event: &'a OutboxEvent) -> ConsumerFuture<'a> {
    found(pool, event)
}

fn found<'a>(pool: &'a PgPool, event: &'a OutboxEvent) -> ConsumerFuture<'a> {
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

fn uuid_field(payload: &Value, name: &str) -> Result<Uuid, ConsumeError> {
    payload
        .get(name)
        .and_then(Value::as_str)
        .and_then(|s| s.parse::<Uuid>().ok())
        .filter(|id| !id.is_nil())
        .ok_or(ConsumeError::Malformed)
}

/// workflow's `approval.decided` v1 for a `member_role_change` request
/// (TEAM-05): the request is rechecked and applied, rejected or lapsed.
/// Other kinds are retail's and ignored here.
pub fn approval_decided<'a>(pool: &'a PgPool, event: &'a OutboxEvent) -> ConsumerFuture<'a> {
    Box::pin(async move {
        let payload = &event.payload;
        if payload.get("kind").and_then(Value::as_str) != Some("member_role_change") {
            return Ok(());
        }
        let approved = match payload.get("status").and_then(Value::as_str) {
            Some("approved") => true,
            Some("rejected") => false,
            _ => return Err(ConsumeError::Malformed),
        };
        let decision = RoleChangeDecision {
            approval_id: uuid_field(payload, "approval_id")?,
            request_id: uuid_field(payload, "subject_id")?,
            approved,
            decided_by_user_id: uuid_field(payload, "decided_by_user_id")?,
        };
        let organization = event.organization_id.ok_or(ConsumeError::Malformed)?;
        let result = db::team::apply_role_change(
            pool,
            organization,
            event.event_id,
            &event.correlation_id,
            decision,
        )
        .await;
        finish(event, "apply_role_change", result)
    })
}

/// shared's `owner_action.approved` v1 (slice S): ScanPay staff's suspension
/// or removal of an Owner, approved by a second staff member, is rechecked
/// and carried out, or lapses.
pub fn owner_action_approved<'a>(pool: &'a PgPool, event: &'a OutboxEvent) -> ConsumerFuture<'a> {
    Box::pin(async move {
        let payload = &event.payload;
        let approved = OwnerActionApproved {
            owner_action_id: uuid_field(payload, "owner_action_id")?,
            owner_user_id: uuid_field(payload, "owner_user_id")?,
            remove: match payload.get("kind").and_then(Value::as_str) {
                Some("remove") => true,
                Some("suspend") => false,
                _ => return Err(ConsumeError::Malformed),
            },
            version: event.aggregate_version,
        };
        let organization = event.organization_id.ok_or(ConsumeError::Malformed)?;
        let (id, correlation) = (event.event_id, &event.correlation_id);
        let result =
            db::team::apply_owner_action(pool, organization, id, correlation, approved).await;
        finish(event, "apply_owner_action", result)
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
