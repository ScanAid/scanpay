//! Authentication (05 §4 TX-2 step 1): an access token resolves to a live
//! session through the `shared_auth` lookup function, never to anything a
//! request says about itself.
//!
//! Access tokens are opaque and checked in the database on every request;
//! only their SHA-256 hash is stored (decided 17 Dec 2026). A token is
//! random, so a fast hash is enough: there is nothing to guess.

use std::{fmt, str::FromStr};

use scanpay_types::OrganizationId;
use sha2::{Digest, Sha256};
use sqlx::{
    FromRow, PgPool, Postgres, Transaction,
    postgres::{PgArguments, PgRow},
    query::{Query, QueryAs, QueryScalar},
};
use uuid::Uuid;

use crate::{Authenticated, TRANSACTION_TIMEOUT, domain::Shared, sealed::Sealed};

/// An access token as presented by a client. Its text never appears in
/// `Debug` output, logs or errors.
#[derive(Clone)]
pub struct AccessToken(String);

/// The shape every token must have before it reaches the database: 32 to 128
/// characters of the URL-safe base64 alphabet (Proposed, with session issue).
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("access token is malformed")]
pub struct MalformedAccessToken;

impl FromStr for AccessToken {
    type Err = MalformedAccessToken;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let well_formed = (32..=128).contains(&s.len())
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
        well_formed
            .then(|| Self(s.to_owned()))
            .ok_or(MalformedAccessToken)
    }
}

impl fmt::Debug for AccessToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("AccessToken(..)")
    }
}

impl AccessToken {
    /// The value stored as `user_sessions.access_token_hash`.
    pub fn hash(&self) -> [u8; 32] {
        Sha256::digest(self.0.as_bytes()).into()
    }
}

/// A user with a live session. The organization is the one bound to the
/// session by `select_organization` (R-01), if any.
#[derive(Debug, Clone)]
pub struct SignedIn {
    user_id: Uuid,
    session_id: Uuid,
    organization_id: Option<OrganizationId>,
}

impl SignedIn {
    pub fn user_id(&self) -> Uuid {
        self.user_id
    }

    pub fn session_id(&self) -> Uuid {
        self.session_id
    }

    /// The tenant context for this session, or `None` before
    /// `select_organization`: such a session reaches no tenant data.
    pub fn organization(&self) -> Option<Authenticated> {
        self.organization_id.map(|organization_id| Authenticated {
            organization_id,
            user_id: self.user_id,
        })
    }
}

/// Resolves a token to its live session: not rotated, not revoked, access
/// unexpired, user `active`. Anything else is `None`, with no detail, so a
/// caller can't tell an unknown token from an expired one.
pub async fn authenticate(
    pool: &PgPool,
    token: &AccessToken,
) -> Result<Option<SignedIn>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    sqlx::query("SET TRANSACTION READ ONLY")
        .execute(&mut *tx)
        .await?;
    sqlx::query(Shared::SET_ROLE).execute(&mut *tx).await?;
    sqlx::query(TRANSACTION_TIMEOUT).execute(&mut *tx).await?;
    let row: Option<(Uuid, Uuid, Option<Uuid>, String)> = sqlx::query_as(
        "SELECT session_id, user_id, organization_id, user_status \
         FROM shared.session_by_access_token($1)",
    )
    .bind(token.hash().as_slice())
    .fetch_optional(&mut *tx)
    .await?;
    tx.commit().await?;

    Ok(row.filter(|(.., status)| status == "active").map(
        |(session_id, user_id, organization_id, _)| SignedIn {
            user_id,
            session_id,
            // A stored organization id is never nil.
            organization_id: organization_id.and_then(|id| OrganizationId::try_from(id).ok()),
        },
    ))
}

/// A cashier at an enrolled terminal (04 §8.0.1): a live cashier session,
/// its device and till, its user and its organization, all from server-side
/// records. POS commands run for this, never for a bare user session.
#[derive(Debug, Clone)]
pub struct Cashier {
    cashier_session_id: Uuid,
    organization_id: OrganizationId,
    device_id: Uuid,
    till_id: Uuid,
    user_id: Uuid,
}

impl Cashier {
    pub fn cashier_session_id(&self) -> Uuid {
        self.cashier_session_id
    }

    pub fn organization_id(&self) -> OrganizationId {
        self.organization_id
    }

    pub fn device_id(&self) -> Uuid {
        self.device_id
    }

    /// The till the device is enrolled for.
    pub fn till_id(&self) -> Uuid {
        self.till_id
    }

    pub fn user_id(&self) -> Uuid {
        self.user_id
    }

    pub(crate) fn context(&self) -> Authenticated {
        Authenticated {
            organization_id: self.organization_id,
            user_id: self.user_id,
        }
    }
}

/// A member at an enrolled, active till of an organization who has just
/// given their right PIN (slice 1, ADR-018), with no session yet: what
/// [`CommandTx::run_terminal`](crate::CommandTx::run_terminal) runs a
/// command for. Only shared's PIN sign-in builds one, after the device's
/// signed challenge and the PIN both check out; the runner still checks the
/// membership and permission inside the transaction. Built with
/// [`Terminal::at_till`], it is a member's PIN given at a till where a
/// cashier is signed in (slice 2): the command also runs only while that
/// cashier session is live, and its audit record names it.
#[derive(Debug, Clone)]
pub struct Terminal {
    organization_id: OrganizationId,
    device_id: Uuid,
    user_id: Uuid,
    cashier: Option<Cashier>,
}

impl Terminal {
    pub fn after_pin_check(
        organization_id: OrganizationId,
        device_id: Uuid,
        user_id: Uuid,
    ) -> Self {
        Self {
            organization_id,
            device_id,
            user_id,
            cashier: None,
        }
    }

    /// `user_id`'s PIN, checked by shared on `cashier`'s device, in its
    /// organization.
    pub fn at_till(cashier: &Cashier, user_id: Uuid) -> Self {
        Self {
            organization_id: cashier.organization_id(),
            device_id: cashier.device_id(),
            user_id,
            cashier: Some(cashier.clone()),
        }
    }

    pub(crate) fn context(&self) -> Authenticated {
        Authenticated {
            organization_id: self.organization_id,
            user_id: self.user_id,
        }
    }

    /// The till's cashier session, for a PIN given at a live till.
    pub fn cashier(&self) -> Option<&Cashier> {
        self.cashier.as_ref()
    }

    pub fn organization_id(&self) -> OrganizationId {
        self.organization_id
    }

    pub fn device_id(&self) -> Uuid {
        self.device_id
    }

    pub fn user_id(&self) -> Uuid {
        self.user_id
    }
}

/// Resolves a cashier token (a bearer token on a POS request) to its live
/// session through `shared.cashier_by_token`: active, within 12 hours of its
/// start and 2 of its last request, on an active device, for an active
/// user. Anything else is `None`, with no detail. The lookup marks an expired
/// session so and moves `last_seen_at` forward, so this transaction commits.
pub async fn authenticate_cashier(
    pool: &PgPool,
    token: &AccessToken,
) -> Result<Option<Cashier>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    sqlx::query(Shared::SET_ROLE).execute(&mut *tx).await?;
    sqlx::query(TRANSACTION_TIMEOUT).execute(&mut *tx).await?;
    let row: Option<(Uuid, Uuid, Uuid, Uuid, Uuid)> = sqlx::query_as(
        "SELECT cashier_session_id, organization_id, device_id, till_ref, user_id \
         FROM shared.cashier_by_token($1)",
    )
    .bind(token.hash().as_slice())
    .fetch_optional(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(row.and_then(
        |(cashier_session_id, organization_id, device_id, till_id, user_id)| {
            Some(Cashier {
                cashier_session_id,
                // A stored organization id is never nil.
                organization_id: OrganizationId::try_from(organization_id).ok()?,
                device_id,
                till_id,
                user_id,
            })
        },
    ))
}

/// A sign-in transaction (ADR-017 A2, decided 17 Dec 2026: lookup, then
/// context). It runs as `shared_producer`. It starts with no user context, so
/// only the `shared_auth` functions reach anything; once the domain's lookup
/// has found or created the user, `act_as_user` sets `app.user_id`, and from
/// then on row-level security limits it to that user's rows. The user is
/// chosen once.
///
/// It has no organization context, except for `select_organization` (R-01),
/// which enters the organization the user asked for so it can check their
/// membership there through organization's view, and issues a session bound
/// to it only if that check passes.
///
/// The user id comes from the domain's lookup, not from this type: review
/// every caller for that (05 TX-5 residual risk).
pub struct AuthTx {
    tx: Transaction<'static, Postgres>,
    user_id: Option<Uuid>,
    organization_id: Option<OrganizationId>,
}

impl AuthTx {
    pub async fn begin(pool: &PgPool) -> Result<Self, sqlx::Error> {
        let mut tx = pool.begin().await?;
        sqlx::query(Shared::SET_ROLE).execute(&mut *tx).await?;
        sqlx::query(TRANSACTION_TIMEOUT).execute(&mut *tx).await?;
        Ok(Self {
            tx,
            user_id: None,
            organization_id: None,
        })
    }

    /// Sets the user context. Calling it again with the same user is
    /// harmless; another user is refused.
    pub async fn act_as_user(&mut self, user_id: Uuid) -> Result<(), sqlx::Error> {
        match self.user_id {
            Some(current) if current == user_id => Ok(()),
            Some(_) => Err(sqlx::Error::Protocol(
                "an auth transaction acts as one user only".into(),
            )),
            None => {
                sqlx::query("SELECT set_config('app.user_id', $1, true)")
                    .bind(user_id.to_string())
                    .execute(&mut *self.tx)
                    .await?;
                self.user_id = Some(user_id);
                Ok(())
            }
        }
    }

    /// Sets the organization context, after the user and once, so the caller
    /// can check the user's membership there. Entering it grants nothing: rows
    /// stay limited to the user's own and to what that organization's
    /// policies show.
    pub async fn enter_organization(
        &mut self,
        organization_id: OrganizationId,
    ) -> Result<(), sqlx::Error> {
        if self.user_id.is_none() {
            return Err(sqlx::Error::Protocol(
                "an auth transaction chooses its user before an organization".into(),
            ));
        }
        match self.organization_id {
            Some(current) if current == organization_id => Ok(()),
            Some(_) => Err(sqlx::Error::Protocol(
                "an auth transaction enters one organization only".into(),
            )),
            None => {
                sqlx::query("SELECT set_config('app.organization_id', $1, true)")
                    .bind(organization_id.to_string())
                    .execute(&mut *self.tx)
                    .await?;
                self.organization_id = Some(organization_id);
                Ok(())
            }
        }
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

    /// Commits. Dropping the transaction instead rolls it back.
    pub async fn commit(self) -> Result<(), sqlx::Error> {
        self.tx.commit().await
    }
}
