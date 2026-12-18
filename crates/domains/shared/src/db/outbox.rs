//! The outbox dispatcher (04 §8.0.6, CR-9; decided 18 Dec 2026): one due
//! event at a time, delivered to every consumer registered for its type and
//! version, each in its own transaction, then published, retried with
//! backoff, or dead-lettered. Delivery is at least once: a crash after a
//! consumer commits delivers the event again, and consumers deduplicate.

use scanpay_tx::{ConsumeError, ConsumerFuture, DispatchTx, OutboxEvent};
use sqlx::PgPool;
use tracing::{debug, error, warn};
use uuid::Uuid;

use crate::domain::outbox::{AfterFailure, after_failure};

/// A consumer of one event type and version, from the domain that owns its
/// effect. The worker lists them.
#[derive(Debug, Clone, Copy)]
pub struct Consumer {
    pub event_type: &'static str,
    pub event_version: i32,
    /// For logs: `<domain>.<purpose>`.
    pub name: &'static str,
    pub consume: for<'a> fn(&'a PgPool, &'a OutboxEvent) -> ConsumerFuture<'a>,
}

/// What happened to the event the dispatcher took.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Dispatched {
    Published { event_id: Uuid, consumers: usize },
    Retrying { event_id: Uuid, attempt: i32 },
    DeadLettered { event_id: Uuid },
}

/// Delivers the oldest due event, if any. Consumers run in list order; the
/// first failure stops the attempt, and the next attempt runs them all
/// again, since each deduplicates.
pub async fn dispatch_one(
    pool: &PgPool,
    consumers: &[Consumer],
) -> Result<Option<Dispatched>, sqlx::Error> {
    let Some(claim) = DispatchTx::claim_next(pool).await? else {
        return Ok(None);
    };
    let event = claim.event().clone();
    let attempt = event.attempts + 1;
    let mut delivered = 0;
    for consumer in consumers
        .iter()
        .filter(|c| c.event_type == event.event_type && c.event_version == event.event_version)
    {
        match (consumer.consume)(pool, &event).await {
            Ok(()) => delivered += 1,
            Err(ConsumeError::Malformed) => {
                error!(
                    event_id = %event.event_id,
                    event_type = %event.event_type,
                    producer = %event.producer,
                    consumer = consumer.name,
                    "malformed event dead-lettered"
                );
                claim.dead_letter("malformed_event").await?;
                return Ok(Some(Dispatched::DeadLettered {
                    event_id: event.event_id,
                }));
            }
            Err(ConsumeError::Retryable(code)) => {
                return match after_failure(attempt) {
                    AfterFailure::RetryIn(delay) => {
                        warn!(
                            event_id = %event.event_id,
                            event_type = %event.event_type,
                            consumer = consumer.name,
                            attempt,
                            code = %code,
                            "delivery failed; will retry"
                        );
                        claim.retry_in(delay, &code).await?;
                        Ok(Some(Dispatched::Retrying {
                            event_id: event.event_id,
                            attempt,
                        }))
                    }
                    AfterFailure::DeadLetter => {
                        error!(
                            event_id = %event.event_id,
                            event_type = %event.event_type,
                            producer = %event.producer,
                            consumer = consumer.name,
                            attempt,
                            code = %code,
                            "delivery attempts exhausted; event dead-lettered"
                        );
                        claim.dead_letter(&code).await?;
                        Ok(Some(Dispatched::DeadLettered {
                            event_id: event.event_id,
                        }))
                    }
                };
            }
        }
    }
    claim.published().await?;
    debug!(
        event_id = %event.event_id,
        event_type = %event.event_type,
        consumers = delivered,
        "event published"
    );
    Ok(Some(Dispatched::Published {
        event_id: event.event_id,
        consumers: delivered,
    }))
}
