//! Step-up (TEAM-05; decided by Mwapsam 19 Dec 2026): the session signs a
//! one-time server challenge with its sign-in device key, and is stepped up
//! for [`STEP_UP_LASTS`]. Runs in one `AuthTx` as the user, like the other
//! sign-in flows: no idempotency key, because the challenge is the key: the
//! step-up takes its id, so a retry with the same challenge shows the same
//! step-up and makes no second one.
//!
//! No audit record: a step-up changes no organization's data, and the
//! command that needed it is audited where it runs.

use std::time::{SystemTime, UNIX_EPOCH};

use scanpay_tx::{AuthTx, SignedIn};
use sqlx::PgPool;
use uuid::Uuid;

use crate::domain::{
    auth::{AuthKey, DeviceKey},
    cashier::ChallengeError,
    step_up::{STEP_UP_LASTS, StepUpChallenge},
};

/// A step-up, as the API returns it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SteppedUp {
    pub step_up_id: Uuid,
    /// Whole seconds left.
    pub expires_in: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepUpRefusal {
    /// Not sealed by this server for this session, malformed, or the
    /// signature doesn't verify with the session's sign-in key.
    ChallengeInvalid,
    ChallengeExpired,
    /// The session ended, or its sign-in key was revoked.
    Unauthenticated,
}

impl StepUpRefusal {
    pub fn code(self) -> &'static str {
        match self {
            Self::ChallengeInvalid => "challenge_invalid",
            Self::ChallengeExpired => "challenge_expired",
            Self::Unauthenticated => "unauthenticated",
        }
    }
}

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("the clock is after 1970")
        .as_secs() as i64
}

/// Steps the caller's session up, if `challenge` was issued to it and
/// `signature` is its sign-in key's.
pub async fn step_up(
    pool: &PgPool,
    caller: &SignedIn,
    key: &AuthKey,
    challenge: &str,
    signature: &[u8],
) -> Result<Result<SteppedUp, StepUpRefusal>, sqlx::Error> {
    let mut tx = AuthTx::begin(pool).await?;
    tx.act_as_user(caller.user_id()).await?;
    let credential: Option<(Vec<u8>,)> = tx
        .fetch_optional(
            sqlx::query_as(
                "SELECT c.public_key FROM shared.user_sessions s \
                 JOIN shared.user_credentials c ON c.id = s.device_credential_id \
                 WHERE s.id = $1 AND s.rotated_at IS NULL AND s.revoked_at IS NULL \
                   AND s.expires_at > clock_timestamp() AND c.revoked_at IS NULL",
            )
            .bind(caller.session_id()),
        )
        .await?;
    let Some((public_key,)) = credential else {
        return Ok(Err(StepUpRefusal::Unauthenticated));
    };
    let device = DeviceKey::from_spki_der(&public_key)
        .map_err(|_| sqlx::Error::Protocol("a stored sign-in key does not parse".into()))?;
    let id = match StepUpChallenge::verify(
        key,
        challenge,
        caller.session_id(),
        &device,
        signature,
        now_unix(),
    ) {
        Ok(id) => id,
        Err(ChallengeError::Invalid) => return Ok(Err(StepUpRefusal::ChallengeInvalid)),
        Err(ChallengeError::Expired) => return Ok(Err(StepUpRefusal::ChallengeExpired)),
    };

    tx.execute(
        sqlx::query(
            "INSERT INTO shared.session_step_ups \
                 (id, user_id, session_id, stepped_up_at, expires_at) \
                 SELECT $1, $2, $3, t.now, t.now + $4::bigint * interval '1 second' \
                 FROM (SELECT clock_timestamp() AS now) t \
                 ON CONFLICT (id) DO NOTHING",
        )
        .bind(id)
        .bind(caller.user_id())
        .bind(caller.session_id())
        .bind(STEP_UP_LASTS.as_secs() as i64),
    )
    .await?;
    // The challenge is sealed for this session, so a stored row is this
    // session's own: a retry shows it.
    let expires_in: i64 = tx
        .fetch_scalar(
            sqlx::query_scalar(
                "SELECT floor(extract(epoch FROM expires_at - clock_timestamp()))::bigint \
                 FROM shared.session_step_ups WHERE id = $1",
            )
            .bind(id),
        )
        .await?;
    if expires_in <= 0 {
        return Ok(Err(StepUpRefusal::ChallengeExpired));
    }
    tx.commit().await?;
    Ok(Ok(SteppedUp {
        step_up_id: id,
        expires_in,
    }))
}
