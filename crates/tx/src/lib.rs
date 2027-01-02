//! Transaction primitives (05 §4, TX-1 to TX-12; Draft 0.1, Proposed).
//!
//! `ReadTx` and `CommandTx` are the only way domain code reaches PostgreSQL.
//! A handle sets the domain's producer role, the transaction timeout and the
//! organization context itself; domain code never runs `SET`, `SET ROLE` or
//! `set_config` (checked by `tests/boundaries.rs`).
//!
//! **Built:** `authenticate` (an access token to its live session, through
//! `shared_auth`), `CommandTx` for commands that run before an organization
//! exists (`create_organization`), `CommandTx::run_member` for commands by a
//! member of the session's organization, authorized inside the transaction
//! against organization's `member_permissions_v1` (TX-5), and
//! `ReadTx::begin_member`, a read authorized the same way, and
//! `CommandTx::run_system` for commands an event triggers, with no user
//! (organization's founding membership), and `DispatchTx`, which claims
//! outbox events as `shared_dispatcher` for the worker. POS authorization
//! (18 Dec 2026): `authenticate_cashier`, `CommandTx::run_pos` and
//! `ReadTx::begin_pos`, which check the cashier session and its device
//! inside the transaction before the membership and permission.
//! Guests at a restaurant table (V32, M3): `find_table_code` and
//! `authenticate_guest` find the organization, and `CommandTx::run_guest` and
//! `ReadTx::begin_guest` run there with no user and no permission.
//! **Not built yet:** step-up (CR-5): a permission that requires step-up is
//! refused.
//!
//! A handle can't be built outside this crate:
//!
//! ```compile_fail,E0451
//! // tx_01: no handle without the runner, which authorizes first.
//! let _ = scanpay_tx::CommandTx::<scanpay_tx::domain::Shared> { tx: todo!() };
//! ```

mod auth;
mod command;
mod guest;
mod outbox;
#[cfg(feature = "test-support")]
pub mod testing;

pub use auth::{
    AccessToken, AuthTx, Cashier, MalformedAccessToken, SignedIn, Terminal, authenticate,
    authenticate_cashier,
};
pub use command::{
    Audit, Command, CommandError, CommandTx, Completed, Decision, Event, Fingerprint,
    HandlerFuture, Outcome, SystemCommand,
};
pub use guest::{
    Guest, GuestCaller, GuestCode, GuestToken, MalformedGuestCredential, TableCode,
    authenticate_guest, find_table_code,
};
pub use outbox::{ConsumeError, ConsumerFuture, DispatchTx, OutboxEvent};

use std::marker::PhantomData;

use scanpay_types::OrganizationId;
use sqlx::{
    FromRow, PgPool, Postgres, Transaction,
    postgres::{PgArguments, PgRow},
    query::{QueryAs, QueryScalar},
};
use uuid::Uuid;

/// The ten domains (ADR-012). Sealed: only this crate defines them, so only
/// this crate holds the `SET ROLE` statements.
pub mod domain {
    use super::{Domain, sealed::Sealed};

    pub struct Shared;
    pub struct Organization;
    pub struct Workflow;
    pub struct Messaging;
    pub struct Commerce;
    pub struct Payments;
    pub struct Retail;
    pub struct Finance;
    pub struct Notifications;
    pub struct Support;

    impl Sealed for Shared {
        const NAME: &'static str = "shared";
        const SET_ROLE: &'static str = "SET LOCAL ROLE shared_producer";
    }
    impl Sealed for Organization {
        const NAME: &'static str = "organization";
        const SET_ROLE: &'static str = "SET LOCAL ROLE organization_producer";
    }
    impl Sealed for Workflow {
        const NAME: &'static str = "workflow";
        const SET_ROLE: &'static str = "SET LOCAL ROLE workflow_producer";
    }
    impl Sealed for Messaging {
        const NAME: &'static str = "messaging";
        const SET_ROLE: &'static str = "SET LOCAL ROLE messaging_producer";
    }
    impl Sealed for Commerce {
        const NAME: &'static str = "commerce";
        const SET_ROLE: &'static str = "SET LOCAL ROLE commerce_producer";
    }
    impl Sealed for Payments {
        const NAME: &'static str = "payments";
        const SET_ROLE: &'static str = "SET LOCAL ROLE payments_producer";
    }
    impl Sealed for Retail {
        const NAME: &'static str = "retail";
        const SET_ROLE: &'static str = "SET LOCAL ROLE retail_producer";
    }
    impl Sealed for Finance {
        const NAME: &'static str = "finance";
        const SET_ROLE: &'static str = "SET LOCAL ROLE finance_producer";
    }
    impl Sealed for Notifications {
        const NAME: &'static str = "notifications";
        const SET_ROLE: &'static str = "SET LOCAL ROLE notifications_producer";
    }
    impl Sealed for Support {
        const NAME: &'static str = "support";
        const SET_ROLE: &'static str = "SET LOCAL ROLE support_producer";
    }

    impl Domain for Shared {}
    impl Domain for Organization {}
    impl Domain for Workflow {}
    impl Domain for Messaging {}
    impl Domain for Commerce {}
    impl Domain for Payments {}
    impl Domain for Retail {}
    impl Domain for Finance {}
    impl Domain for Notifications {}
    impl Domain for Support {}
}

mod sealed {
    /// Not nameable outside this crate, so neither is `SET_ROLE`.
    pub trait Sealed {
        /// The `producer` value of its audit records and events.
        const NAME: &'static str;
        const SET_ROLE: &'static str;
    }
}

/// A domain whose producer role a transaction runs as (TX-4).
pub trait Domain: sealed::Sealed + Send + Sync + 'static {}

/// Who is calling, resolved from server-side records only (TX-2 step 1).
/// The organization never comes from a request.
#[derive(Debug, Clone)]
pub struct Authenticated {
    organization_id: OrganizationId,
    user_id: Uuid,
}

impl Authenticated {
    pub fn organization_id(&self) -> OrganizationId {
        self.organization_id
    }

    pub fn user_id(&self) -> Uuid {
        self.user_id
    }

    /// For tests only, until authentication exists.
    #[cfg(feature = "test-support")]
    pub fn for_tests(organization_id: OrganizationId, user_id: Uuid) -> Self {
        Self {
            organization_id,
            user_id,
        }
    }
}

/// A read-only transaction as domain `D`'s producer role, scoped to one
/// organization (TX-3). It has no way to write and can't become a write.
pub struct ReadTx<D: Domain> {
    tx: Transaction<'static, Postgres>,
    _domain: PhantomData<D>,
}

impl<D: Domain> ReadTx<D> {
    /// Opens the transaction: READ ONLY from its first statement, then the
    /// producer role, the timeout and the organization context (TX-3 step 2).
    /// Everything is `SET LOCAL`, so it ends with the transaction and a pooled
    /// connection goes back with no role and no context (TX-4).
    pub async fn begin(pool: &PgPool, auth: &Authenticated) -> Result<Self, sqlx::Error> {
        let mut tx = pool.begin().await?;
        sqlx::query("SET TRANSACTION READ ONLY")
            .execute(&mut *tx)
            .await?;
        sqlx::query(D::SET_ROLE).execute(&mut *tx).await?;
        sqlx::query(TRANSACTION_TIMEOUT).execute(&mut *tx).await?;
        sqlx::query(
            "SELECT set_config('app.organization_id', $1, true), \
             set_config('app.user_id', $2, true)",
        )
        .bind(auth.organization_id.to_string())
        .bind(auth.user_id.to_string())
        .execute(&mut *tx)
        .await?;
        Ok(Self {
            tx,
            _domain: PhantomData,
        })
    }

    /// Opens a read for the signed-in user with no organization context
    /// (decided by Mwapsam 19 Dec 2026): only rows that a policy shows this
    /// user are visible, such as invitations to their own verified phone.
    /// No organization's tenant rows are reachable from it.
    pub async fn begin_user(pool: &PgPool, signed_in: &SignedIn) -> Result<Self, sqlx::Error> {
        let mut tx = pool.begin().await?;
        sqlx::query("SET TRANSACTION READ ONLY")
            .execute(&mut *tx)
            .await?;
        sqlx::query(D::SET_ROLE).execute(&mut *tx).await?;
        sqlx::query(TRANSACTION_TIMEOUT).execute(&mut *tx).await?;
        sqlx::query("SELECT set_config('app.user_id', $1, true)")
            .bind(signed_in.user_id().to_string())
            .execute(&mut *tx)
            .await?;
        Ok(Self {
            tx,
            _domain: PhantomData,
        })
    }

    /// Opens a read for ScanPay staff in an organization they don't belong to
    /// (slice S): the signed-in user and `organization_id` as context, and no
    /// membership check. Only shared's staff reads open it, after checking
    /// the caller's staff scope, and what they read checks that scope again
    /// (`shared.organization_owners`).
    pub async fn begin_staff(
        pool: &PgPool,
        signed_in: &SignedIn,
        organization_id: OrganizationId,
    ) -> Result<Self, sqlx::Error> {
        let auth = Authenticated {
            organization_id,
            user_id: signed_in.user_id(),
        };
        Self::begin(pool, &auth).await
    }

    /// Opens a read in an organization with no user (slice 1): what a shared
    /// till reads before anyone has given a PIN, in the organization its
    /// device is enrolled in, such as who may sign in there. Only shared's
    /// PIN sign-in opens it, after the device's signed challenge checks out.
    pub async fn begin_device(
        pool: &PgPool,
        organization_id: OrganizationId,
    ) -> Result<Self, sqlx::Error> {
        let mut tx = pool.begin().await?;
        sqlx::query("SET TRANSACTION READ ONLY")
            .execute(&mut *tx)
            .await?;
        sqlx::query(D::SET_ROLE).execute(&mut *tx).await?;
        sqlx::query(TRANSACTION_TIMEOUT).execute(&mut *tx).await?;
        sqlx::query("SELECT set_config('app.organization_id', $1, true)")
            .bind(organization_id.to_string())
            .execute(&mut *tx)
            .await?;
        Ok(Self {
            tx,
            _domain: PhantomData,
        })
    }

    /// Opens a read for a member of the session's organization: the same
    /// transaction as `begin`, then authorized exactly as a member command is
    /// (TX-5): `organization_not_selected`, `membership_inactive`,
    /// `organization_inactive`, `not_permitted` or `step_up_required`. With
    /// no permission, any active member may read (a read open to every role,
    /// 05 §2). A refusal keeps nothing.
    pub async fn begin_member(
        pool: &PgPool,
        signed_in: &SignedIn,
        permission: Option<&'static str>,
    ) -> Result<Self, CommandError> {
        let Some(auth) = signed_in.organization() else {
            return Err(CommandError::Refused("organization_not_selected"));
        };
        let mut read = Self::begin(pool, &auth).await?;
        if let Some(code) = command::member_refusal(&mut read.tx, auth.user_id, permission).await? {
            return Err(CommandError::Refused(code));
        }
        Ok(read)
    }

    /// Opens a read for a cashier at an enrolled terminal: the same
    /// transaction as `begin`, in the cashier's organization, then the
    /// cashier session and device checks of a POS command
    /// (`session_not_active`, `device_revoked`) and the member checks of
    /// `begin_member`. A refusal keeps nothing.
    pub async fn begin_pos(
        pool: &PgPool,
        cashier: &Cashier,
        permission: Option<&'static str>,
    ) -> Result<Self, CommandError> {
        let mut read = Self::begin(pool, &cashier.context()).await?;
        if let Some(code) = command::cashier_refusal(&mut read.tx, cashier).await? {
            return Err(CommandError::Refused(code));
        }
        if let Some(code) =
            command::member_refusal(&mut read.tx, cashier.user_id(), permission).await?
        {
            return Err(CommandError::Refused(code));
        }
        Ok(read)
    }

    /// Opens a read for a member whose PIN shared has just checked at a till
    /// where a cashier is signed in ([`Terminal::at_till`]): as `begin_pos`
    /// for that cashier's session and device, and as `begin_member` for the
    /// PIN's owner, whose `permission` it checks. A refusal keeps nothing.
    pub async fn begin_terminal(
        pool: &PgPool,
        at_till: &Terminal,
        permission: &'static str,
    ) -> Result<Self, CommandError> {
        let mut read = Self::begin(pool, &at_till.context()).await?;
        if let Some(cashier) = at_till.cashier()
            && let Some(code) = command::cashier_refusal(&mut read.tx, cashier).await?
        {
            return Err(CommandError::Refused(code));
        }
        let (tx, user_id) = (&mut read.tx, at_till.user_id());
        if let Some(code) = command::member_refusal(tx, user_id, Some(permission)).await? {
            return Err(CommandError::Refused(code));
        }
        Ok(read)
    }

    /// Opens a read for a guest at a restaurant table (V32, M3): in the
    /// organization their code or token names, with no user and no
    /// permission, refused `organization_inactive` unless it is active. The
    /// reader checks that the code still works or whose sitting it is.
    pub async fn begin_guest(pool: &PgPool, caller: &GuestCaller) -> Result<Self, CommandError> {
        let mut read = Self::begin_device(pool, caller.organization_id()).await?;
        match command::organization_refusal(&mut read.tx).await? {
            Some(code) => Err(CommandError::Refused(code)),
            None => Ok(read),
        }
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

    /// Runs a query that returns rows.
    pub async fn fetch_all<'q, O>(
        &mut self,
        query: QueryAs<'q, Postgres, O, PgArguments>,
    ) -> Result<Vec<O>, sqlx::Error>
    where
        O: Send + Unpin + for<'r> FromRow<'r, PgRow>,
    {
        query.fetch_all(&mut *self.tx).await
    }

    /// Ends the transaction. Dropping the handle instead rolls it back.
    pub async fn finish(self) -> Result<(), sqlx::Error> {
        self.tx.commit().await
    }
}

/// TX-6, Proposed default for API transactions (TX-12 item 6). PostgreSQL 17
/// counts it from this `SET`, and ends the whole session when it fires.
const TRANSACTION_TIMEOUT: &str = "SET LOCAL transaction_timeout = '5s'";
