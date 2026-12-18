//! Outbox delivery (04 §8.0.6, CR-9; decided 18 Dec 2026). `DispatchTx`
//! claims one due event as `shared_dispatcher` (ADR-017 A3), which reads
//! every organization's events and may change only the delivery columns, and
//! records what happened to it. Consumers get the event as an [`OutboxEvent`]
//! and answer with a [`ConsumerFuture`].

use std::{future::Future, pin::Pin, time::Duration};

use scanpay_types::OrganizationId;
use serde_json::Value;
use sqlx::{PgPool, Postgres, Transaction};
use uuid::Uuid;

/// The claim's own timeout (Proposed): it holds the event's row lock while
/// every consumer runs its own command, each with the usual 5 s.
const DISPATCH_TIMEOUT: &str = "SET LOCAL transaction_timeout = '30s'";

/// One outbox event, as written by its producer (04 §8.0.6).
#[derive(Debug, Clone, PartialEq)]
pub struct OutboxEvent {
    pub event_id: Uuid,
    pub event_type: String,
    pub event_version: i32,
    pub producer: String,
    pub organization_id: Option<OrganizationId>,
    pub aggregate_type: String,
    pub aggregate_id: Uuid,
    pub aggregate_version: i64,
    pub correlation_id: String,
    pub payload: Value,
    /// Delivery attempts before this one.
    pub attempts: i32,
}

/// Why a consumer could not handle an event.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ConsumeError {
    /// Retrying can't help: the event is not what its type and version say.
    #[error("malformed event")]
    Malformed,
    /// Try again later. The code (a SQLSTATE or a short name, never a
    /// database message) is stored as the event's `last_error`.
    #[error("retryable: {0}")]
    Retryable(String),
}

/// What a consumer returns: boxed and `Send`, like a command handler's.
pub type ConsumerFuture<'a> = Pin<Box<dyn Future<Output = Result<(), ConsumeError>> + Send + 'a>>;

/// A claimed event: its row stays locked until the claim records an outcome.
/// Dropping the claim releases it unchanged, so the event is delivered again.
pub struct DispatchTx {
    tx: Transaction<'static, Postgres>,
    event: OutboxEvent,
}

type Row = (
    Uuid,
    String,
    i32,
    String,
    Option<Uuid>,
    String,
    Uuid,
    i64,
    String,
    Value,
    i32,
);

impl DispatchTx {
    /// Claims the oldest due event that no other dispatcher holds. An event
    /// waits until its next attempt is due, and while an earlier version of
    /// its aggregate is undelivered, dead-lettered included, so consumers see
    /// each aggregate in order.
    pub async fn claim_next(pool: &PgPool) -> Result<Option<Self>, sqlx::Error> {
        let mut tx = pool.begin().await?;
        sqlx::query("SET LOCAL ROLE shared_dispatcher")
            .execute(&mut *tx)
            .await?;
        sqlx::query(DISPATCH_TIMEOUT).execute(&mut *tx).await?;
        let row: Option<Row> = sqlx::query_as(
            "SELECT e.event_id, e.event_type, e.event_version, e.producer, e.organization_id, \
                    e.aggregate_type, e.aggregate_id, e.aggregate_version, e.correlation_id, \
                    e.payload, e.attempts \
             FROM shared.outbox_events e \
             WHERE e.published_at IS NULL AND e.dead_lettered_at IS NULL \
               AND (e.next_attempt_at IS NULL OR e.next_attempt_at <= clock_timestamp()) \
               AND NOT EXISTS ( \
                   SELECT 1 FROM shared.outbox_events earlier \
                   WHERE earlier.published_at IS NULL \
                     AND earlier.producer = e.producer \
                     AND earlier.aggregate_type = e.aggregate_type \
                     AND earlier.aggregate_id = e.aggregate_id \
                     AND earlier.aggregate_version < e.aggregate_version) \
             ORDER BY e.occurred_at, e.event_id \
             LIMIT 1 \
             FOR UPDATE OF e SKIP LOCKED",
        )
        .fetch_optional(&mut *tx)
        .await?;
        let Some(row) = row else {
            tx.commit().await?;
            return Ok(None);
        };
        let organization_id = match row.4 {
            Some(id) => Some(OrganizationId::try_from(id).map_err(|_| {
                sqlx::Error::Protocol("an outbox event has a nil organization".into())
            })?),
            None => None,
        };
        Ok(Some(Self {
            tx,
            event: OutboxEvent {
                event_id: row.0,
                event_type: row.1,
                event_version: row.2,
                producer: row.3,
                organization_id,
                aggregate_type: row.5,
                aggregate_id: row.6,
                aggregate_version: row.7,
                correlation_id: row.8,
                payload: row.9,
                attempts: row.10,
            },
        }))
    }

    pub fn event(&self) -> &OutboxEvent {
        &self.event
    }

    /// Every consumer has it: delivered.
    pub async fn published(mut self) -> Result<(), sqlx::Error> {
        sqlx::query(
            "UPDATE shared.outbox_events \
             SET published_at = clock_timestamp(), attempts = attempts + 1, last_error = NULL, \
                 next_attempt_at = NULL \
             WHERE event_id = $1",
        )
        .bind(self.event.event_id)
        .execute(&mut *self.tx)
        .await?;
        self.tx.commit().await
    }

    /// The attempt failed: try again after `delay`.
    pub async fn retry_in(mut self, delay: Duration, code: &str) -> Result<(), sqlx::Error> {
        sqlx::query(
            "UPDATE shared.outbox_events \
             SET attempts = attempts + 1, last_error = $2, \
                 next_attempt_at = clock_timestamp() + make_interval(secs => $3) \
             WHERE event_id = $1",
        )
        .bind(self.event.event_id)
        .bind(code)
        .bind(delay.as_secs_f64())
        .execute(&mut *self.tx)
        .await?;
        self.tx.commit().await
    }

    /// The attempt failed and no retry will help: kept, never claimed again,
    /// until an operator replays or closes it (CR-9).
    pub async fn dead_letter(mut self, code: &str) -> Result<(), sqlx::Error> {
        sqlx::query(
            "UPDATE shared.outbox_events \
             SET attempts = attempts + 1, last_error = $2, dead_lettered_at = clock_timestamp(), \
                 next_attempt_at = NULL \
             WHERE event_id = $1",
        )
        .bind(self.event.event_id)
        .bind(code)
        .execute(&mut *self.tx)
        .await?;
        self.tx.commit().await
    }
}
