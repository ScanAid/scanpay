//! `CommandTx` (05 §4 TX-2, TX-5 to TX-9): commands that come before any
//! organization exists (`create_organization`; decided 17 Dec 2026), commands
//! by a member of the session's organization, authorized against
//! organization's membership view (TX-5; 18 Dec 2026), and system commands
//! that an event triggers, with no user (organization's founding membership;
//! 18 Dec 2026).
//!
//! The runner owns every step, so none can be skipped or reordered: role,
//! timeout and context; authorization; the command key, then a savepoint;
//! the handler; then the audit record, the events and the key's outcome, all
//! in one transaction. The handler only decides.

use std::{future::Future, marker::PhantomData, pin::Pin, time::Duration};

use scanpay_types::{IdempotencyKey, OrganizationId, new_id};
use serde_json::Value;
use sha2::{Digest, Sha256};
use sqlx::{
    FromRow, PgConnection, PgPool, Postgres, Transaction,
    postgres::{PgArguments, PgRow},
    query::{Query, QueryAs, QueryScalar},
};
use uuid::Uuid;

use crate::{
    Cashier, Domain, GuestCaller, SignedIn, TRANSACTION_TIMEOUT, Terminal,
    domain::{Commerce, Organization, Retail, Shared, Workflow},
    sealed::Sealed,
};

/// TX-6, Proposed (TX-12 item 6): attempts in all, for serialization
/// failures and deadlocks only.
const MAX_ATTEMPTS: u32 = 3;

/// A versioned hash of the request in its canonical form (TX-7). The version
/// changes whenever the command's canonical form does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fingerprint {
    version: i16,
    hash: [u8; 32],
}

impl Fingerprint {
    /// # Panics
    /// If `version` is not positive: versions are constants in code.
    pub fn new(version: i16, canonical: &[u8]) -> Self {
        assert!(version > 0, "fingerprint versions start at 1");
        Self {
            version,
            hash: Sha256::digest(canonical).into(),
        }
    }
}

/// One command as received: what it is, its idempotency key, its request
/// fingerprint and the request id that correlates its records.
#[derive(Debug, Clone)]
pub struct Command {
    kind: &'static str,
    key: IdempotencyKey,
    fingerprint: Fingerprint,
    correlation_id: String,
    sensitive: bool,
    target: Option<(&'static str, Uuid)>,
}

impl Command {
    pub fn new(
        kind: &'static str,
        key: IdempotencyKey,
        fingerprint: Fingerprint,
        correlation_id: &str,
    ) -> Self {
        Self {
            kind,
            key,
            fingerprint,
            correlation_id: correlation_id.to_owned(),
            sensitive: false,
            target: None,
        }
    }

    /// Marks the command sensitive (R9): its refusals are then audited too.
    /// An authorization refusal in its own committed transaction with no key
    /// (R-05); a business refusal beside its stored key, in the same
    /// transaction (05 TX-8).
    pub fn sensitive(mut self) -> Self {
        self.sensitive = true;
        self
    }

    /// The existing record the command acts on, as its success audit names
    /// it, when the request names it by id: a refusal's audit record names
    /// it too. Leave it unset when the request names no existing record,
    /// rather than guess one.
    pub fn target(mut self, target_type: &'static str, target_id: Uuid) -> Self {
        self.target = Some((target_type, target_id));
        self
    }
}

/// Writes the refusal audit record of a sensitive command (R9; R-05 and 05
/// TX-8): the command kind as the action, its target if it names one, the
/// refusal code and the actor. Nothing for a command that isn't sensitive.
async fn audit_refusal(
    conn: &mut PgConnection,
    organization_id: Option<OrganizationId>,
    producer: &'static str,
    actor: Actor,
    command: &Command,
    code: &str,
) -> Result<(), sqlx::Error> {
    if !command.sensitive {
        return Ok(());
    }
    let (target_type, target_id) = command.target.unzip();
    sqlx::query(
        "INSERT INTO shared.audit_records \
         (id, organization_id, producer, actor_kind, actor_ref, session_ref, device_ref, \
          action, target_type, target_id, outcome, refusal_code, correlation_id, occurred_at) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, 'refused', $11, $12, \
                 clock_timestamp())",
    )
    .bind(new_id())
    .bind(organization_id.map(|o| o.as_uuid()))
    .bind(producer)
    .bind(actor.kind())
    .bind(actor.reference())
    .bind(actor.session_id())
    .bind(actor.device_id())
    .bind(command.kind)
    .bind(target_type)
    .bind(target_id)
    .bind(code)
    .bind(&command.correlation_id)
    .execute(conn)
    .await?;
    Ok(())
}

/// A command no user sent: an event triggered it (Organization 0.4 §5.0).
/// Its key is the triggering event's id, so a redelivered event replays the
/// stored outcome, and its events name that event as their cause.
#[derive(Debug, Clone)]
pub struct SystemCommand {
    kind: &'static str,
    event_id: Uuid,
    fingerprint: Fingerprint,
    correlation_id: String,
}

impl SystemCommand {
    pub fn new(
        kind: &'static str,
        event_id: Uuid,
        fingerprint: Fingerprint,
        correlation_id: &str,
    ) -> Self {
        Self {
            kind,
            event_id,
            fingerprint,
            correlation_id: correlation_id.to_owned(),
        }
    }
}

/// Who a command runs for: recorded on its audit record and its events.
/// A cashier is a user too; their session is the cashier session, and the
/// device is recorded beside it (04 §8.0.1).
#[derive(Debug, Clone, Copy)]
enum Actor {
    User {
        user_id: Uuid,
        session_id: Uuid,
    },
    Cashier {
        user_id: Uuid,
        cashier_session_id: Uuid,
        device_id: Uuid,
    },
    /// A member at a till who has just given their PIN: no session of
    /// their own; the till's cashier session when one is signed in there.
    Terminal {
        user_id: Uuid,
        device_id: Uuid,
        cashier_session_id: Option<Uuid>,
    },
    /// Someone at a restaurant table (V32, M3): no user. Their phone, once it
    /// has joined a sitting.
    Guest {
        phone_id: Option<Uuid>,
    },
    System,
}

impl Actor {
    fn kind(self) -> &'static str {
        match self {
            Actor::User { .. } | Actor::Cashier { .. } | Actor::Terminal { .. } => "user",
            Actor::Guest { .. } => "guest",
            Actor::System => "system",
        }
    }

    /// Who an audit record or an event names: the user, or the guest's phone.
    fn reference(self) -> Option<Uuid> {
        match self {
            Actor::Guest { phone_id } => phone_id,
            other => other.user_id(),
        }
    }

    fn user_id(self) -> Option<Uuid> {
        match self {
            Actor::User { user_id, .. }
            | Actor::Cashier { user_id, .. }
            | Actor::Terminal { user_id, .. } => Some(user_id),
            Actor::Guest { .. } | Actor::System => None,
        }
    }

    fn session_id(self) -> Option<Uuid> {
        match self {
            Actor::User { session_id, .. } => Some(session_id),
            Actor::Cashier {
                cashier_session_id, ..
            } => Some(cashier_session_id),
            Actor::Terminal {
                cashier_session_id, ..
            } => cashier_session_id,
            Actor::Guest { .. } | Actor::System => None,
        }
    }

    fn device_id(self) -> Option<Uuid> {
        match self {
            Actor::Cashier { device_id, .. } | Actor::Terminal { device_id, .. } => Some(device_id),
            Actor::User { .. } | Actor::Guest { .. } | Actor::System => None,
        }
    }
}

/// The audit record a successful command writes (R9). Actor, session,
/// organization, outcome and time are filled in by the runner.
#[derive(Debug, Clone)]
pub struct Audit {
    action: &'static str,
    target_type: &'static str,
    target_id: Uuid,
    reason: Option<String>,
}

impl Audit {
    pub fn new(action: &'static str, target_type: &'static str, target_id: Uuid) -> Self {
        Self {
            action,
            target_type,
            target_id,
            reason: None,
        }
    }

    /// Why, or on what scope, when the target alone doesn't say (an export's
    /// period). Never personal data.
    pub fn reason(mut self, reason: String) -> Self {
        self.reason = Some(reason);
        self
    }
}

/// An event for the outbox (04 §8.0.6). Id, producer, organization, time,
/// correlation, causation (the command key, or the event that triggered a
/// system command) and actor are filled in by the runner.
#[derive(Debug, Clone)]
pub struct Event {
    event_type: &'static str,
    event_version: i32,
    aggregate_type: &'static str,
    aggregate_id: Uuid,
    aggregate_version: i64,
    payload: Value,
}

impl Event {
    pub fn new(
        event_type: &'static str,
        event_version: i32,
        aggregate_type: &'static str,
        aggregate_id: Uuid,
        aggregate_version: i64,
        payload: Value,
    ) -> Self {
        Self {
            event_type,
            event_version,
            aggregate_type,
            aggregate_id,
            aggregate_version,
            payload,
        }
    }
}

/// What a handler decided.
#[derive(Debug, Clone)]
pub enum Decision {
    /// Keep the work: the audit record is required, and the events are
    /// written with it.
    Commit {
        result: Value,
        audit: Audit,
        events: Vec<Event>,
    },
    /// A business refusal: the handler's work is rolled back to the
    /// savepoint, and the refusal is stored so a retry returns it (TX-8).
    Refuse { code: &'static str },
}

/// A command's stored outcome, the same on every replay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Succeeded(Value),
    Refused(String),
}

/// The outcome, and whether it was stored by an earlier request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Completed {
    pub outcome: Outcome,
    pub replayed: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum CommandError {
    /// The session no longer stands (the user is closed or gone).
    #[error("not authenticated")]
    Unauthenticated,
    /// An authorization refusal. Not stored: access may change, so a retry is
    /// checked again (TX-8).
    #[error("refused: {0}")]
    Refused(&'static str),
    /// Same key, different request (R-07).
    #[error("idempotency_conflict")]
    IdempotencyConflict,
    /// Everything rolled back, key included; a retry runs afresh, and after
    /// a lost connection the outcome is unknown until the caller retries.
    #[error("database error")]
    Database(#[from] sqlx::Error),
}

/// A write transaction as domain `D`'s producer role, open only inside the
/// runner, after authorization and the command key.
pub struct CommandTx<D: Domain> {
    tx: Transaction<'static, Postgres>,
    /// `None` only for a platform command (`run_platform`).
    organization_id: Option<OrganizationId>,
    actor: Actor,
    key_id: Uuid,
    causation_id: Uuid,
    /// The command's kind and idempotency key (for a system command, its
    /// event id): what a step-up is bound to.
    kind: &'static str,
    request_key: Uuid,
    _domain: PhantomData<D>,
}

impl<D: Domain> CommandTx<D> {
    /// The organization the command runs in. Before an organization exists,
    /// the id the new organization must take: generated by the server.
    ///
    /// # Panics
    ///
    /// In a platform command (`run_platform`), which runs in no
    /// organization: its handler never asks.
    pub fn organization_id(&self) -> OrganizationId {
        self.organization_id
            .expect("a platform command runs in no organization")
    }

    /// The signed-in user the command runs for; `None` for a system
    /// command or a guest's.
    pub fn user_id(&self) -> Option<Uuid> {
        self.actor.user_id()
    }

    /// Consumes this command's step-up (TEAM-05 and CR-5): the signed-in
    /// user's unconsumed, unexpired step-up result for this session and
    /// organization, made for this command's kind and idempotency key, while
    /// the session and its sign-in key are live. True if one was consumed.
    /// Call it after deciding the command needs one: a refusal rolls back to
    /// the savepoint, so a refused command leaves the step-up unconsumed. A
    /// cashier or system command never has one.
    pub async fn consume_step_up(&mut self) -> Result<bool, sqlx::Error> {
        let Actor::User { session_id, .. } = self.actor else {
            return Ok(false);
        };
        sqlx::query_scalar("SELECT shared.consume_step_up($1, $2, $3, $4)")
            .bind(session_id)
            .bind(self.kind)
            .bind(self.request_key)
            .bind(self.key_id)
            .fetch_one(&mut *self.tx)
            .await
    }

    /// Runs a statement; returns the rows affected.
    pub async fn execute<'q>(
        &mut self,
        query: Query<'q, Postgres, PgArguments>,
    ) -> Result<u64, sqlx::Error> {
        Ok(query.execute(&mut *self.tx).await?.rows_affected())
    }

    /// Runs a query that returns one value.
    pub async fn fetch_scalar<'q, O>(
        &mut self,
        query: QueryScalar<'q, Postgres, O, PgArguments>,
    ) -> Result<O, sqlx::Error>
    where
        O: Send + Unpin,
        (O,): Send + Unpin + for<'r> FromRow<'r, PgRow>,
    {
        query.fetch_one(&mut *self.tx).await
    }

    /// Runs a query that returns at most one row.
    pub async fn fetch_optional<'q, O>(
        &mut self,
        query: QueryAs<'q, Postgres, O, PgArguments>,
    ) -> Result<Option<O>, sqlx::Error>
    where
        O: Send + Unpin + for<'r> FromRow<'r, PgRow>,
    {
        query.fetch_optional(&mut *self.tx).await
    }

    /// Runs a query that returns any number of rows.
    pub async fn fetch_all<'q, O>(
        &mut self,
        query: QueryAs<'q, Postgres, O, PgArguments>,
    ) -> Result<Vec<O>, sqlx::Error>
    where
        O: Send + Unpin + for<'r> FromRow<'r, PgRow>,
    {
        query.fetch_all(&mut *self.tx).await
    }

    async fn write_audit(
        &mut self,
        audit: &Audit,
        correlation_id: &str,
    ) -> Result<(), sqlx::Error> {
        sqlx::query(
            "INSERT INTO shared.audit_records \
             (id, organization_id, producer, actor_kind, actor_ref, session_ref, device_ref, \
              action, target_type, target_id, reason, outcome, correlation_id, occurred_at) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, 'succeeded', $12, \
                     clock_timestamp())",
        )
        .bind(new_id())
        .bind(self.organization_id.map(|o| o.as_uuid()))
        .bind(D::NAME)
        .bind(self.actor.kind())
        .bind(self.actor.reference())
        .bind(self.actor.session_id())
        .bind(self.actor.device_id())
        .bind(audit.action)
        .bind(audit.target_type)
        .bind(audit.target_id)
        .bind(audit.reason.as_deref())
        .bind(correlation_id)
        .execute(&mut *self.tx)
        .await?;
        Ok(())
    }

    async fn write_event(
        &mut self,
        event: &Event,
        correlation_id: &str,
    ) -> Result<(), sqlx::Error> {
        sqlx::query(
            "INSERT INTO shared.outbox_events \
             (event_id, event_type, event_version, producer, organization_id, aggregate_type, \
              aggregate_id, aggregate_version, occurred_at, correlation_id, causation_id, \
              actor_kind, actor_ref, payload) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, clock_timestamp(), $9, $10, $11, $12, $13)",
        )
        .bind(new_id())
        .bind(event.event_type)
        .bind(event.event_version)
        .bind(D::NAME)
        .bind(self.organization_id.map(|o| o.as_uuid()))
        .bind(event.aggregate_type)
        .bind(event.aggregate_id)
        .bind(event.aggregate_version)
        .bind(correlation_id)
        .bind(self.causation_id)
        .bind(self.actor.kind())
        .bind(self.actor.reference())
        .bind(&event.payload)
        .execute(&mut *self.tx)
        .await?;
        Ok(())
    }
}

/// What a command handler returns: its decision, as a boxed `Send` future
/// that borrows only the transaction. Boxed because stable Rust can't
/// require an async closure's future to be `Send`, and every HTTP handler
/// must be. So a handler owns what it uses: clone inputs into it, and use an
/// `Arc` for anything shared with the caller.
pub type HandlerFuture<'t> =
    Pin<Box<dyn Future<Output = Result<Decision, sqlx::Error>> + Send + 't>>;

impl CommandTx<Retail> {
    /// Runs a command for a guest at a restaurant table (V32, M3; 05 TX-5):
    /// as retail's producer, in the organization their table code or phone
    /// token names, with no user in the context, no membership and no
    /// permission. An organization that isn't active is refused
    /// `organization_inactive`. So its handlers give a guest nothing but the
    /// table they sit at: each checks, under its locks, that the code still
    /// works or the sitting is still open, and reaches only that table's
    /// rows. Keyed in the organization to no user; the audit record's actor is
    /// `guest`, naming the phone once it has joined. Serialization failures
    /// and deadlocks rerun the whole command (R-09).
    pub async fn run_guest<F>(
        pool: &PgPool,
        caller: &GuestCaller,
        command: Command,
        mut handler: F,
    ) -> Result<Completed, CommandError>
    where
        F: for<'t> FnMut(&'t mut CommandTx<Retail>) -> HandlerFuture<'t> + Send,
    {
        let mut attempt = 1;
        loop {
            match Self::attempt_guest(pool, caller, &command, &mut handler).await {
                Err(CommandError::Database(err))
                    if attempt < MAX_ATTEMPTS && is_retryable(&err) =>
                {
                    attempt += 1;
                    tokio::time::sleep(jitter()).await;
                }
                other => return other,
            }
        }
    }

    async fn attempt_guest<F>(
        pool: &PgPool,
        caller: &GuestCaller,
        command: &Command,
        handler: &mut F,
    ) -> Result<Completed, CommandError>
    where
        F: for<'t> FnMut(&'t mut CommandTx<Retail>) -> HandlerFuture<'t> + Send,
    {
        let organization_id = caller.organization_id();
        let actor = Actor::Guest {
            phone_id: caller.phone_id(),
        };
        let mut tx = pool.begin().await?;
        sqlx::query(Retail::SET_ROLE).execute(&mut *tx).await?;
        sqlx::query(TRANSACTION_TIMEOUT).execute(&mut *tx).await?;
        sqlx::query("SELECT set_config('app.organization_id', $1, true)")
            .bind(organization_id.to_string())
            .execute(&mut *tx)
            .await?;
        let refusal = organization_refusal(&mut tx).await?;
        Self::keyed(tx, organization_id, actor, refusal, command, handler).await
    }
}

impl CommandTx<Shared> {
    /// Runs a command that comes before any organization exists, keyed to the
    /// signed-in user (05 TX-7). The handle's organization id is generated
    /// here, for the organization the command creates. Serialization
    /// failures and deadlocks rerun the whole command, so the handler must
    /// have no effect outside its transaction (R-09).
    pub async fn run_before_organization<F>(
        pool: &PgPool,
        signed_in: &SignedIn,
        command: Command,
        handler: F,
    ) -> Result<Completed, CommandError>
    where
        F: for<'t> FnMut(&'t mut CommandTx<Shared>) -> HandlerFuture<'t> + Send,
    {
        Self::run_for_user(pool, signed_in, command, true, handler).await
    }

    /// Runs a ScanPay staff command that belongs to no organization, such
    /// as inviting staff or revoking a grant (slice R2b): as shared's
    /// producer, with the signed-in user's context and **no** organization
    /// context, keyed to the user as before an organization exists, and
    /// audited with no organization, naming the user. The handler
    /// authorizes (its staff scope); a held user is refused `user_held`. It
    /// writes no events: an event names its organization (CR-1), and no
    /// platform event exists yet. Never call `organization_id()` in it.
    pub async fn run_platform<F>(
        pool: &PgPool,
        signed_in: &SignedIn,
        command: Command,
        handler: F,
    ) -> Result<Completed, CommandError>
    where
        F: for<'t> FnMut(&'t mut CommandTx<Shared>) -> HandlerFuture<'t> + Send,
    {
        Self::run_for_user(pool, signed_in, command, false, handler).await
    }

    /// A user's command outside any existing organization: in a new one's
    /// context when `new_organization`, else in none.
    async fn run_for_user<F>(
        pool: &PgPool,
        signed_in: &SignedIn,
        command: Command,
        new_organization: bool,
        mut handler: F,
    ) -> Result<Completed, CommandError>
    where
        F: for<'t> FnMut(&'t mut CommandTx<Shared>) -> HandlerFuture<'t> + Send,
    {
        let mut attempt = 1;
        loop {
            match Self::attempt(pool, signed_in, &command, new_organization, &mut handler).await {
                Err(CommandError::Database(err))
                    if attempt < MAX_ATTEMPTS && is_retryable(&err) =>
                {
                    attempt += 1;
                    tokio::time::sleep(jitter()).await;
                }
                other => return other,
            }
        }
    }

    async fn attempt<F>(
        pool: &PgPool,
        signed_in: &SignedIn,
        command: &Command,
        new_organization: bool,
        handler: &mut F,
    ) -> Result<Completed, CommandError>
    where
        F: for<'t> FnMut(&'t mut CommandTx<Shared>) -> HandlerFuture<'t> + Send,
    {
        let organization_id = new_organization
            .then(|| OrganizationId::try_from(new_id()).expect("a new UUIDv7 is never nil"));
        let user_id = signed_in.user_id();

        // TX-2 steps 2 to 5.
        let mut tx = pool.begin().await?;
        sqlx::query(Shared::SET_ROLE).execute(&mut *tx).await?;
        sqlx::query(TRANSACTION_TIMEOUT).execute(&mut *tx).await?;
        sqlx::query(
            "SELECT set_config('app.organization_id', $1, true), \
             set_config('app.user_id', $2, true)",
        )
        .bind(organization_id.map(|o| o.to_string()).unwrap_or_default())
        .bind(user_id.to_string())
        .execute(&mut *tx)
        .await?;

        // Step 6: authorize. Any signed-in user may, unless held (04 §8.0.4);
        // the handler checks anything more (a staff scope).
        let status: Option<String> =
            sqlx::query_scalar("SELECT status FROM shared.users WHERE id = $1")
                .bind(user_id)
                .fetch_optional(&mut *tx)
                .await?;
        match status.as_deref() {
            Some("active") => {}
            Some("held") => return Err(CommandError::Refused("user_held")),
            _ => return Err(CommandError::Unauthenticated),
        }

        // Step 7: the key first, then the savepoint. A concurrent duplicate
        // waits here on the unique index until the first ends (shr_04).
        let key_id = new_id();
        let inserted = sqlx::query(
            "INSERT INTO shared.command_keys \
             (id, organization_id, user_id, command_kind, key, fingerprint_version, fingerprint, \
              created_at) \
             VALUES ($1, NULL, $2, $3, $4, $5, $6, clock_timestamp()) \
             ON CONFLICT (user_id, command_kind, key) WHERE organization_id IS NULL DO NOTHING",
        )
        .bind(key_id)
        .bind(user_id)
        .bind(command.kind)
        .bind(command.key.as_uuid())
        .bind(command.fingerprint.version)
        .bind(command.fingerprint.hash.as_slice())
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if inserted == 0 {
            return replay(
                sqlx::query_as(
                    "SELECT fingerprint_version, fingerprint, outcome, refusal_code, result \
                     FROM shared.command_keys \
                     WHERE organization_id IS NULL AND user_id = $1 \
                       AND command_kind = $2 AND key = $3",
                )
                .bind(user_id)
                .bind(command.kind)
                .bind(command.key.as_uuid())
                .fetch_one(&mut *tx)
                .await?,
                command.fingerprint,
            );
        }
        sqlx::query("SAVEPOINT command").execute(&mut *tx).await?;

        let mut handle = CommandTx {
            tx,
            organization_id,
            actor: Actor::User {
                user_id,
                session_id: signed_in.session_id(),
            },
            key_id,
            causation_id: key_id,
            kind: command.kind,
            request_key: command.key.as_uuid(),
            _domain: PhantomData,
        };
        let decision = handler(&mut handle).await?;
        handle
            .complete(decision, &command.correlation_id, Some(command))
            .await
    }
}

impl<D: KeyTable> CommandTx<D> {
    /// Runs a system command in `organization_id`, as `D`'s producer: no user, no session and
    /// no authorization, because no one asked for it; an event did. The worker's
    /// consumer of that event calls this, and so does the API, once for each
    /// till session whose close held offline sales stop (slice 2f). Keyed by
    /// the event's id (Organization 0.4 §5.0), so a redelivery replays the stored
    /// outcome. Serialization failures and deadlocks rerun the whole command
    /// (R-09).
    pub async fn run_system<F>(
        pool: &PgPool,
        organization_id: OrganizationId,
        command: SystemCommand,
        mut handler: F,
    ) -> Result<Completed, CommandError>
    where
        F: for<'t> FnMut(&'t mut CommandTx<D>) -> HandlerFuture<'t> + Send,
    {
        let mut attempt = 1;
        loop {
            match Self::attempt_system(pool, organization_id, &command, &mut handler).await {
                Err(CommandError::Database(err))
                    if attempt < MAX_ATTEMPTS && is_retryable(&err) =>
                {
                    attempt += 1;
                    tokio::time::sleep(jitter()).await;
                }
                other => return other,
            }
        }
    }

    async fn attempt_system<F>(
        pool: &PgPool,
        organization_id: OrganizationId,
        command: &SystemCommand,
        handler: &mut F,
    ) -> Result<Completed, CommandError>
    where
        F: for<'t> FnMut(&'t mut CommandTx<D>) -> HandlerFuture<'t> + Send,
    {
        // TX-2 steps 2 to 5, with no user context.
        let mut tx = pool.begin().await?;
        sqlx::query(D::SET_ROLE).execute(&mut *tx).await?;
        sqlx::query(TRANSACTION_TIMEOUT).execute(&mut *tx).await?;
        sqlx::query("SELECT set_config('app.organization_id', $1, true)")
            .bind(organization_id.to_string())
            .execute(&mut *tx)
            .await?;

        // Step 7: the key first, then the savepoint.
        let key = OrganizationKey {
            organization_id,
            user_id: None,
            kind: command.kind,
            key: command.event_id,
            fingerprint: command.fingerprint,
        };
        let key_id = match Self::insert_key(&mut tx, &key).await? {
            Ok(key_id) => key_id,
            Err(replayed) => return replayed,
        };

        let mut handle = CommandTx {
            tx,
            organization_id: Some(organization_id),
            actor: Actor::System,
            key_id,
            causation_id: command.event_id,
            kind: command.kind,
            request_key: command.event_id,
            _domain: PhantomData,
        };
        let decision = handler(&mut handle).await?;
        // A system command is never sensitive: no one asked for it.
        handle
            .complete(decision, &command.correlation_id, None)
            .await
    }
}

impl<D: KeyTable> CommandTx<D> {
    /// Runs a command for a signed-in user in an organization they are not a
    /// member of: accepting an invitation (organization; decided by Mwapsam
    /// 19 Dec 2026) or a founding claim (shared; decided 27 Dec 2026).
    /// As `D`'s producer, with the user and `organization_id` as
    /// context, keyed in that organization to the user, audited as the user;
    /// no membership check, so the handler authorizes, and it must lock and
    /// recheck the row that names this user before writing anything.
    /// `organization_id` must come from a row the user could see only by
    /// policy (the invitation or claim addressed to their own verified phone), never
    /// from the request: review every caller for that (05 TX-5 residual
    /// risk, as for `AuthTx`). Serialization failures and deadlocks rerun the
    /// whole command (R-09).
    pub async fn run_for_invitee<F>(
        pool: &PgPool,
        signed_in: &SignedIn,
        organization_id: OrganizationId,
        command: Command,
        mut handler: F,
    ) -> Result<Completed, CommandError>
    where
        F: for<'t> FnMut(&'t mut CommandTx<D>) -> HandlerFuture<'t> + Send,
    {
        let mut attempt = 1;
        loop {
            let result =
                Self::attempt_invitee(pool, signed_in, organization_id, &command, &mut handler)
                    .await;
            match result {
                Err(CommandError::Database(err))
                    if attempt < MAX_ATTEMPTS && is_retryable(&err) =>
                {
                    attempt += 1;
                    tokio::time::sleep(jitter()).await;
                }
                other => return other,
            }
        }
    }

    async fn attempt_invitee<F>(
        pool: &PgPool,
        signed_in: &SignedIn,
        organization_id: OrganizationId,
        command: &Command,
        handler: &mut F,
    ) -> Result<Completed, CommandError>
    where
        F: for<'t> FnMut(&'t mut CommandTx<D>) -> HandlerFuture<'t> + Send,
    {
        let user_id = signed_in.user_id();
        let actor = Actor::User {
            user_id,
            session_id: signed_in.session_id(),
        };
        let mut tx = pool.begin().await?;
        sqlx::query(D::SET_ROLE).execute(&mut *tx).await?;
        sqlx::query(TRANSACTION_TIMEOUT).execute(&mut *tx).await?;
        sqlx::query(
            "SELECT set_config('app.organization_id', $1, true), \
             set_config('app.user_id', $2, true)",
        )
        .bind(organization_id.to_string())
        .bind(user_id.to_string())
        .execute(&mut *tx)
        .await?;
        Self::keyed(tx, organization_id, actor, None, command, handler).await
    }
}

mod keyed {
    /// The domains with a `command_keys` table, and the statements that
    /// insert a command's organization-scoped key, read a stored one and
    /// store its outcome. Sealed: not nameable outside this crate.
    pub trait KeyTable: crate::Domain {
        /// `$1` id, `$2` organization, `$3` user (NULL for a system
        /// command), `$4` kind, `$5` key, `$6` fingerprint version, `$7`
        /// fingerprint. Inserts nothing for a duplicate.
        const INSERT_KEY: &'static str;
        /// `$1` organization, `$2` kind, `$3` key.
        const STORED: &'static str;
        const SUCCEEDED: &'static str;
        const REFUSED: &'static str;
    }
}
use keyed::KeyTable;

impl KeyTable for Shared {
    const INSERT_KEY: &'static str = "INSERT INTO shared.command_keys \
         (id, organization_id, user_id, command_kind, key, fingerprint_version, fingerprint, \
          created_at) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, clock_timestamp()) \
         ON CONFLICT (organization_id, command_kind, key) WHERE organization_id IS NOT NULL \
         DO NOTHING";
    const STORED: &'static str = "SELECT fingerprint_version, fingerprint, outcome, refusal_code, \
         result FROM shared.command_keys \
         WHERE organization_id = $1 AND command_kind = $2 AND key = $3";
    const SUCCEEDED: &'static str = "UPDATE shared.command_keys \
         SET outcome = 'succeeded', result = $2, completed_at = clock_timestamp() WHERE id = $1";
    const REFUSED: &'static str = "UPDATE shared.command_keys \
         SET outcome = 'refused', refusal_code = $2, completed_at = clock_timestamp() WHERE id = $1";
}

impl KeyTable for Organization {
    const INSERT_KEY: &'static str = "INSERT INTO organization.command_keys \
         (id, organization_id, actor_user_id, command_kind, key, fingerprint_version, \
          fingerprint, created_at) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, clock_timestamp()) \
         ON CONFLICT (organization_id, command_kind, key) DO NOTHING";
    const STORED: &'static str = "SELECT fingerprint_version, fingerprint, outcome, refusal_code, \
         result FROM organization.command_keys \
         WHERE organization_id = $1 AND command_kind = $2 AND key = $3";
    const SUCCEEDED: &'static str = "UPDATE organization.command_keys \
         SET outcome = 'succeeded', result = $2, completed_at = clock_timestamp() WHERE id = $1";
    const REFUSED: &'static str = "UPDATE organization.command_keys \
         SET outcome = 'refused', refusal_code = $2, completed_at = clock_timestamp() WHERE id = $1";
}

impl KeyTable for Workflow {
    const INSERT_KEY: &'static str = "INSERT INTO workflow.command_keys \
         (id, organization_id, actor_user_id, command_kind, key, fingerprint_version, \
          fingerprint, created_at) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, clock_timestamp()) \
         ON CONFLICT (organization_id, command_kind, key) DO NOTHING";
    const STORED: &'static str = "SELECT fingerprint_version, fingerprint, outcome, refusal_code, \
         result FROM workflow.command_keys \
         WHERE organization_id = $1 AND command_kind = $2 AND key = $3";
    const SUCCEEDED: &'static str = "UPDATE workflow.command_keys \
         SET outcome = 'succeeded', result = $2, completed_at = clock_timestamp() WHERE id = $1";
    const REFUSED: &'static str = "UPDATE workflow.command_keys \
         SET outcome = 'refused', refusal_code = $2, completed_at = clock_timestamp() WHERE id = $1";
}

impl KeyTable for Commerce {
    const INSERT_KEY: &'static str = "INSERT INTO commerce.command_keys \
         (id, organization_id, actor_user_id, command_kind, key, fingerprint_version, \
          fingerprint, created_at) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, clock_timestamp()) \
         ON CONFLICT (organization_id, command_kind, key) DO NOTHING";
    const STORED: &'static str = "SELECT fingerprint_version, fingerprint, outcome, refusal_code, \
         result FROM commerce.command_keys \
         WHERE organization_id = $1 AND command_kind = $2 AND key = $3";
    const SUCCEEDED: &'static str = "UPDATE commerce.command_keys \
         SET outcome = 'succeeded', result = $2, completed_at = clock_timestamp() WHERE id = $1";
    const REFUSED: &'static str = "UPDATE commerce.command_keys \
         SET outcome = 'refused', refusal_code = $2, completed_at = clock_timestamp() WHERE id = $1";
}

impl KeyTable for Retail {
    const INSERT_KEY: &'static str = "INSERT INTO retail.command_keys \
         (id, organization_id, actor_user_id, command_kind, key, fingerprint_version, \
          fingerprint, created_at) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, clock_timestamp()) \
         ON CONFLICT (organization_id, command_kind, key) DO NOTHING";
    const STORED: &'static str = "SELECT fingerprint_version, fingerprint, outcome, refusal_code, \
         result FROM retail.command_keys \
         WHERE organization_id = $1 AND command_kind = $2 AND key = $3";
    const SUCCEEDED: &'static str = "UPDATE retail.command_keys \
         SET outcome = 'succeeded', result = $2, completed_at = clock_timestamp() WHERE id = $1";
    const REFUSED: &'static str = "UPDATE retail.command_keys \
         SET outcome = 'refused', refusal_code = $2, completed_at = clock_timestamp() WHERE id = $1";
}

/// A command's key in its organization's scope (TX-7).
struct OrganizationKey {
    organization_id: OrganizationId,
    user_id: Option<Uuid>,
    kind: &'static str,
    key: Uuid,
    fingerprint: Fingerprint,
}

/// Authorizes `user_id` for `permission` in the transaction's organization
/// (TX-5), as the transaction's producer role with the context already set.
/// With no permission, any active member passes (every role holds at least
/// `catalogue.read`, so every live membership has rows in the view). Returns
/// `None` when permitted.
pub(crate) async fn member_refusal(
    tx: &mut Transaction<'static, Postgres>,
    user_id: Uuid,
    permission: Option<&'static str>,
) -> Result<Option<&'static str>, sqlx::Error> {
    let membership: Option<(String, bool, bool)> = sqlx::query_as(
        "SELECT membership_status, \
                coalesce(bool_or($2::text IS NULL OR permission_code = $2), false), \
                coalesce(bool_or(permission_code = $2 AND requires_step_up), false) \
         FROM organization.member_permissions_v1 WHERE user_id = $1 \
         GROUP BY membership_status",
    )
    .bind(user_id)
    .bind(permission)
    .fetch_optional(&mut **tx)
    .await?;
    let organization_status: Option<String> =
        sqlx::query_scalar("SELECT status FROM shared.organization_v1")
            .fetch_optional(&mut **tx)
            .await?;
    Ok(authorization_refusal(membership, organization_status))
}

/// Checks a cashier's session and device inside the transaction (05 TX-5),
/// through shared's `cashier_session_v1`, which shows only the
/// organization's active sessions. Returns `None` when both stand.
pub(crate) async fn cashier_refusal(
    tx: &mut Transaction<'static, Postgres>,
    cashier: &Cashier,
) -> Result<Option<&'static str>, sqlx::Error> {
    let session: Option<(bool, String, Uuid)> = sqlx::query_as(
        "SELECT live, device_status, device_id FROM shared.cashier_session_v1 WHERE id = $1",
    )
    .bind(cashier.cashier_session_id())
    .fetch_optional(&mut **tx)
    .await?;
    Ok(match session {
        Some((_, status, _)) if status != "active" => Some("device_revoked"),
        Some((true, _, device_id)) if device_id == cashier.device_id() => None,
        _ => Some("session_not_active"),
    })
}

/// `organization_inactive` unless the transaction's organization is active:
/// all there is to check for a guest, who holds no membership (V32, M3).
pub(crate) async fn organization_refusal(
    tx: &mut Transaction<'static, Postgres>,
) -> Result<Option<&'static str>, sqlx::Error> {
    let status: Option<String> = sqlx::query_scalar("SELECT status FROM shared.organization_v1")
        .fetch_optional(&mut **tx)
        .await?;
    Ok((status.as_deref() != Some("active")).then_some("organization_inactive"))
}

/// What authorization found, in TX-5's order.
fn authorization_refusal(
    membership: Option<(String, bool, bool)>,
    organization_status: Option<String>,
) -> Option<&'static str> {
    let Some((status, permitted, step_up)) = membership else {
        return Some("membership_inactive");
    };
    if status != "active" {
        return Some("membership_inactive");
    }
    if organization_status.as_deref() != Some("active") {
        return Some("organization_inactive");
    }
    if !permitted {
        return Some("not_permitted");
    }
    // Step-up (CR-5) isn't built: fail closed (decided 18 Dec 2026).
    if step_up {
        return Some("step_up_required");
    }
    None
}

impl<D: KeyTable> CommandTx<D> {
    /// Runs a command by a member of the session's organization (05 TX-2).
    /// Inside the transaction, as `D`'s producer and with the session's
    /// organization and user as context, it authorizes first (TX-5; R-11):
    /// a live, active membership (`membership_inactive`), an active
    /// organization (`organization_inactive`), `permission` held by the
    /// member's role (`not_permitted`, DEC-31) and no step-up required
    /// (`step_up_required`, until CR-5). A session with no organization is
    /// refused `organization_not_selected` before anything runs.
    ///
    /// An authorization refusal stores no key, so a retry is checked again
    /// (TX-8); for a sensitive command it is audited (R-05). Then the key,
    /// the savepoint and the handler, as for every command. Serialization
    /// failures and deadlocks rerun the whole command (R-09).
    pub async fn run_member<F>(
        pool: &PgPool,
        signed_in: &SignedIn,
        permission: &'static str,
        command: Command,
        mut handler: F,
    ) -> Result<Completed, CommandError>
    where
        F: for<'t> FnMut(&'t mut CommandTx<D>) -> HandlerFuture<'t> + Send,
    {
        let Some(context) = signed_in.organization() else {
            return Err(CommandError::Refused("organization_not_selected"));
        };
        let mut attempt = 1;
        loop {
            let result = Self::attempt_member(
                pool,
                context.organization_id(),
                signed_in,
                permission,
                &command,
                &mut handler,
            )
            .await;
            match result {
                Err(CommandError::Database(err))
                    if attempt < MAX_ATTEMPTS && is_retryable(&err) =>
                {
                    attempt += 1;
                    tokio::time::sleep(jitter()).await;
                }
                other => return other,
            }
        }
    }

    async fn attempt_member<F>(
        pool: &PgPool,
        organization_id: OrganizationId,
        signed_in: &SignedIn,
        permission: &'static str,
        command: &Command,
        handler: &mut F,
    ) -> Result<Completed, CommandError>
    where
        F: for<'t> FnMut(&'t mut CommandTx<D>) -> HandlerFuture<'t> + Send,
    {
        let user_id = signed_in.user_id();
        let actor = Actor::User {
            user_id,
            session_id: signed_in.session_id(),
        };

        // TX-2 steps 2 to 5: role, timeout, then the context, which comes
        // only from the server-side session.
        let mut tx = pool.begin().await?;
        sqlx::query(D::SET_ROLE).execute(&mut *tx).await?;
        sqlx::query(TRANSACTION_TIMEOUT).execute(&mut *tx).await?;
        sqlx::query(
            "SELECT set_config('app.organization_id', $1, true), \
             set_config('app.user_id', $2, true)",
        )
        .bind(organization_id.to_string())
        .bind(user_id.to_string())
        .execute(&mut *tx)
        .await?;

        // Step 6: authorize, before any domain work.
        let refusal = member_refusal(&mut tx, user_id, Some(permission)).await?;
        Self::keyed(tx, organization_id, actor, refusal, command, handler).await
    }

    /// Runs a command by a cashier at an enrolled terminal (05 TX-2, TX-5;
    /// 04 §8.0.1): in the cashier's organization, as `D`'s producer, it
    /// checks first that the cashier session is still active and live on
    /// this device (`session_not_active`) and the device still active
    /// (`device_revoked`), through shared's `cashier_session_v1`, then the
    /// membership and `permission` exactly as `run_member` does. Refusals are
    /// handled as there; the audit record names the user, the cashier session
    /// and the device. Serialization failures and deadlocks rerun the whole
    /// command (R-09).
    pub async fn run_pos<F>(
        pool: &PgPool,
        cashier: &Cashier,
        permission: &'static str,
        command: Command,
        mut handler: F,
    ) -> Result<Completed, CommandError>
    where
        F: for<'t> FnMut(&'t mut CommandTx<D>) -> HandlerFuture<'t> + Send,
    {
        let mut attempt = 1;
        loop {
            match Self::attempt_pos(pool, cashier, permission, &command, &mut handler).await {
                Err(CommandError::Database(err))
                    if attempt < MAX_ATTEMPTS && is_retryable(&err) =>
                {
                    attempt += 1;
                    tokio::time::sleep(jitter()).await;
                }
                other => return other,
            }
        }
    }

    async fn attempt_pos<F>(
        pool: &PgPool,
        cashier: &Cashier,
        permission: &'static str,
        command: &Command,
        handler: &mut F,
    ) -> Result<Completed, CommandError>
    where
        F: for<'t> FnMut(&'t mut CommandTx<D>) -> HandlerFuture<'t> + Send,
    {
        let organization_id = cashier.organization_id();
        let actor = Actor::Cashier {
            user_id: cashier.user_id(),
            cashier_session_id: cashier.cashier_session_id(),
            device_id: cashier.device_id(),
        };

        // TX-2 steps 2 to 5, from the server-side cashier session only.
        let mut tx = pool.begin().await?;
        sqlx::query(D::SET_ROLE).execute(&mut *tx).await?;
        sqlx::query(TRANSACTION_TIMEOUT).execute(&mut *tx).await?;
        sqlx::query(
            "SELECT set_config('app.organization_id', $1, true), \
             set_config('app.user_id', $2, true)",
        )
        .bind(organization_id.to_string())
        .bind(cashier.user_id().to_string())
        .execute(&mut *tx)
        .await?;

        // Step 6: the device and cashier session, then the member.
        let refusal = match cashier_refusal(&mut tx, cashier).await? {
            Some(code) => Some(code),
            None => member_refusal(&mut tx, cashier.user_id(), Some(permission)).await?,
        };
        Self::keyed(tx, organization_id, actor, refusal, command, handler).await
    }

    /// Runs a command for a member at a shared till who has just proved
    /// themselves with their PIN (slice 1, ADR-018): in the device's
    /// organization, as `D`'s producer, with the member's context, then the
    /// membership and `permission` exactly as `run_member` checks them.
    /// Keyed to the member in that organization; the audit record names the
    /// member and the device, and the till's cashier session for a PIN given
    /// at a live till (checked first, as `run_pos` checks it). Only shared's
    /// PIN checks build the [`Terminal`]. Serialization failures and deadlocks rerun
    /// the whole command (R-09).
    pub async fn run_terminal<F>(
        pool: &PgPool,
        terminal: &Terminal,
        permission: &'static str,
        command: Command,
        mut handler: F,
    ) -> Result<Completed, CommandError>
    where
        F: for<'t> FnMut(&'t mut CommandTx<D>) -> HandlerFuture<'t> + Send,
    {
        let mut attempt = 1;
        loop {
            match Self::attempt_terminal(pool, terminal, permission, &command, &mut handler).await {
                Err(CommandError::Database(err))
                    if attempt < MAX_ATTEMPTS && is_retryable(&err) =>
                {
                    attempt += 1;
                    tokio::time::sleep(jitter()).await;
                }
                other => return other,
            }
        }
    }

    async fn attempt_terminal<F>(
        pool: &PgPool,
        terminal: &Terminal,
        permission: &'static str,
        command: &Command,
        handler: &mut F,
    ) -> Result<Completed, CommandError>
    where
        F: for<'t> FnMut(&'t mut CommandTx<D>) -> HandlerFuture<'t> + Send,
    {
        let organization_id = terminal.organization_id();
        let actor = Actor::Terminal {
            user_id: terminal.user_id(),
            device_id: terminal.device_id(),
            cashier_session_id: terminal.cashier().map(Cashier::cashier_session_id),
        };
        let mut tx = pool.begin().await?;
        sqlx::query(D::SET_ROLE).execute(&mut *tx).await?;
        sqlx::query(TRANSACTION_TIMEOUT).execute(&mut *tx).await?;
        sqlx::query(
            "SELECT set_config('app.organization_id', $1, true), \
             set_config('app.user_id', $2, true)",
        )
        .bind(organization_id.to_string())
        .bind(terminal.user_id().to_string())
        .execute(&mut *tx)
        .await?;
        let refusal = match terminal.cashier() {
            Some(cashier) => cashier_refusal(&mut tx, cashier).await?,
            None => None,
        };
        let refusal = match refusal {
            Some(code) => Some(code),
            None => member_refusal(&mut tx, terminal.user_id(), Some(permission)).await?,
        };
        Self::keyed(tx, organization_id, actor, refusal, command, handler).await
    }

    /// TX-2 steps 6 (its outcome) to 12: an authorization refusal stores no
    /// key and, for a sensitive command, is audited (R-05); otherwise the
    /// key, the savepoint, the handler and the outcome.
    async fn keyed<F>(
        mut tx: Transaction<'static, Postgres>,
        organization_id: OrganizationId,
        actor: Actor,
        refusal: Option<&'static str>,
        command: &Command,
        handler: &mut F,
    ) -> Result<Completed, CommandError>
    where
        F: for<'t> FnMut(&'t mut CommandTx<D>) -> HandlerFuture<'t> + Send,
    {
        if let Some(code) = refusal {
            if command.sensitive {
                // R-05: the refusal is audited and nothing else is kept.
                audit_refusal(
                    &mut tx,
                    Some(organization_id),
                    D::NAME,
                    actor,
                    command,
                    code,
                )
                .await?;
                tx.commit().await?;
            }
            return Err(CommandError::Refused(code));
        }

        // Step 7: the key first, then the savepoint.
        let key = OrganizationKey {
            organization_id,
            user_id: actor.user_id(),
            kind: command.kind,
            key: command.key.as_uuid(),
            fingerprint: command.fingerprint,
        };
        let key_id = match Self::insert_key(&mut tx, &key).await? {
            Ok(key_id) => key_id,
            Err(replayed) => return replayed,
        };

        let mut handle = CommandTx {
            tx,
            organization_id: Some(organization_id),
            actor,
            key_id,
            causation_id: key_id,
            kind: command.kind,
            request_key: command.key.as_uuid(),
            _domain: PhantomData,
        };
        let decision = handler(&mut handle).await?;
        handle
            .complete(decision, &command.correlation_id, Some(command))
            .await
    }

    /// Inserts the key, then the savepoint, and returns the key's id; for a
    /// duplicate, the stored outcome or a conflict instead. A concurrent
    /// duplicate waits on the unique index until the first ends (shr_04).
    async fn insert_key(
        tx: &mut Transaction<'static, Postgres>,
        key: &OrganizationKey,
    ) -> Result<Result<Uuid, Result<Completed, CommandError>>, sqlx::Error> {
        let key_id = new_id();
        let inserted = sqlx::query(D::INSERT_KEY)
            .bind(key_id)
            .bind(key.organization_id.as_uuid())
            .bind(key.user_id)
            .bind(key.kind)
            .bind(key.key)
            .bind(key.fingerprint.version)
            .bind(key.fingerprint.hash.as_slice())
            .execute(&mut **tx)
            .await?
            .rows_affected();
        if inserted == 0 {
            let stored = sqlx::query_as(D::STORED)
                .bind(key.organization_id.as_uuid())
                .bind(key.kind)
                .bind(key.key)
                .fetch_one(&mut **tx)
                .await?;
            return Ok(Err(replay(stored, key.fingerprint)));
        }
        sqlx::query("SAVEPOINT command").execute(&mut **tx).await?;
        Ok(Ok(key_id))
    }

    /// TX-2 steps 10 to 12. `command` is the user's command, whose business
    /// refusal is audited if it is sensitive; `None` for a system command.
    /// The refusal audit is written after the rollback to the savepoint and
    /// in the same transaction as the stored refusal, so both are kept or
    /// neither is (05 TX-8).
    async fn complete(
        mut self,
        decision: Decision,
        correlation_id: &str,
        command: Option<&Command>,
    ) -> Result<Completed, CommandError> {
        let outcome = match decision {
            Decision::Commit {
                result,
                audit,
                events,
            } => {
                self.write_audit(&audit, correlation_id).await?;
                for event in &events {
                    self.write_event(event, correlation_id).await?;
                }
                sqlx::query(D::SUCCEEDED)
                    .bind(self.key_id)
                    .bind(&result)
                    .execute(&mut *self.tx)
                    .await?;
                Outcome::Succeeded(result)
            }
            Decision::Refuse { code } => {
                sqlx::query("ROLLBACK TO SAVEPOINT command")
                    .execute(&mut *self.tx)
                    .await?;
                sqlx::query(D::REFUSED)
                    .bind(self.key_id)
                    .bind(code)
                    .execute(&mut *self.tx)
                    .await?;
                if let Some(command) = command {
                    audit_refusal(
                        &mut self.tx,
                        self.organization_id,
                        D::NAME,
                        self.actor,
                        command,
                        code,
                    )
                    .await?;
                }
                Outcome::Refused(code.to_owned())
            }
        };
        self.tx.commit().await?;
        Ok(Completed {
            outcome,
            replayed: false,
        })
    }
}

type StoredKey = (i16, Vec<u8>, Option<String>, Option<String>, Option<Value>);

/// The stored outcome for a duplicate, or a conflict if the request differs.
/// The open transaction is dropped, so nothing of this attempt commits.
fn replay(stored: StoredKey, fingerprint: Fingerprint) -> Result<Completed, CommandError> {
    let (version, hash, outcome, refusal_code, result) = stored;
    if version != fingerprint.version || hash.as_slice() != fingerprint.hash.as_slice() {
        return Err(CommandError::IdempotencyConflict);
    }
    let outcome = match (outcome.as_deref(), refusal_code, result) {
        (Some("succeeded"), _, Some(result)) => Outcome::Succeeded(result),
        (Some("refused"), Some(code), _) => Outcome::Refused(code),
        // The commit-time check makes this unreachable.
        _ => {
            return Err(CommandError::Database(sqlx::Error::Protocol(
                "a committed command key has no outcome".into(),
            )));
        }
    };
    Ok(Completed {
        outcome,
        replayed: true,
    })
}

/// Serialization failure or deadlock: everything rolled back, safe to rerun.
fn is_retryable(err: &sqlx::Error) -> bool {
    err.as_database_error()
        .and_then(|e| e.code())
        .is_some_and(|code| code == "40001" || code == "40P01")
}

/// 10 to 49 ms, from the random bits of a new UUIDv7.
fn jitter() -> Duration {
    Duration::from_millis(10 + (Uuid::now_v7().as_u128() % 40) as u64)
}
