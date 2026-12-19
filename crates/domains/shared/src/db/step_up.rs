//! Step-up (TEAM-05 and CR-5; decided by Mwapsam 19 Dec 2026): the session
//! signs a one-time server challenge, bound to one command and its
//! idempotency key, with its sign-in device key. That records one step-up
//! result, which the command consumes once, in its own transaction, through
//! `shared.consume_step_up` (`CommandTx::consume_step_up`).
//!
//! Runs in one `AuthTx` as the user, like the other sign-in flows: no
//! idempotency key, because the challenge is the key: the result takes its
//! id, so a retry with the same challenge shows the same result and makes no
//! second one.
//!
//! No audit record: a step-up changes nothing by itself, and the command
//! that consumes it is audited where it runs.

use std::time::{SystemTime, UNIX_EPOCH};

use scanpay_tx::{AuthTx, SignedIn};
use sqlx::PgPool;
use uuid::Uuid;

use crate::domain::{
    auth::{AuthKey, DeviceKey},
    cashier::ChallengeError,
    step_up::{StepUpAction, StepUpChallenge, StepUpRequest},
};

/// A step-up result, as the API returns it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SteppedUp {
    pub step_up_id: Uuid,
    /// Whole seconds left to use it.
    pub expires_in: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepUpRefusal {
    /// The session has no organization: every step-up command runs in one.
    OrganizationNotSelected,
    /// Not sealed by this server for this session, organization, action and
    /// idempotency key, malformed, or the signature doesn't verify with the
    /// session's sign-in key.
    ChallengeInvalid,
    ChallengeExpired,
    /// The session ended, or its sign-in key was revoked.
    Unauthenticated,
}

impl StepUpRefusal {
    pub fn code(self) -> &'static str {
        match self {
            Self::OrganizationNotSelected => "organization_not_selected",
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

/// What a step-up for `action` and `request_key` by `caller` is bound to;
/// `None` before the session selects an organization.
pub fn request_for(
    caller: &SignedIn,
    action: StepUpAction,
    request_key: Uuid,
) -> Option<StepUpRequest> {
    let organization = caller.organization()?;
    Some(StepUpRequest {
        session_id: caller.session_id(),
        organization_id: organization.organization_id().as_uuid(),
        action,
        request_key,
    })
}

/// A challenge for `action` and `request_key`, for the caller's session.
pub fn issue_challenge(
    caller: &SignedIn,
    key: &AuthKey,
    action: StepUpAction,
    request_key: Uuid,
) -> Result<StepUpChallenge, StepUpRefusal> {
    let request =
        request_for(caller, action, request_key).ok_or(StepUpRefusal::OrganizationNotSelected)?;
    Ok(StepUpChallenge::issue(key, &request, now_unix()))
}

/// Records a step-up result for `action` and `request_key`, if `challenge`
/// was issued for exactly them to the caller's session and `signature` is
/// its sign-in key's.
pub async fn step_up(
    pool: &PgPool,
    caller: &SignedIn,
    key: &AuthKey,
    challenge: &str,
    action: StepUpAction,
    request_key: Uuid,
    signature: &[u8],
) -> Result<Result<SteppedUp, StepUpRefusal>, sqlx::Error> {
    let Some(request) = request_for(caller, action, request_key) else {
        return Ok(Err(StepUpRefusal::OrganizationNotSelected));
    };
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
    let (id, expires_at_unix) =
        match StepUpChallenge::verify(key, challenge, &request, &device, signature, now_unix()) {
            Ok(verified) => verified,
            Err(ChallengeError::Invalid) => return Ok(Err(StepUpRefusal::ChallengeInvalid)),
            Err(ChallengeError::Expired) => return Ok(Err(StepUpRefusal::ChallengeExpired)),
        };

    // The result expires with its challenge, measured by the database's
    // clock at one instant: never past it, never more than 2 minutes on.
    tx.execute(
        sqlx::query(
            "INSERT INTO shared.step_up_results \
                 (id, user_id, session_id, organization_id, action, request_key, \
                  completed_at, expires_at) \
             SELECT $1, $2, $3, $4, $5, $6, t.now, \
                    least(to_timestamp($7), t.now + interval '2 minutes') \
             FROM (SELECT clock_timestamp() AS now) t \
             WHERE to_timestamp($7) > t.now \
             ON CONFLICT (id) DO NOTHING",
        )
        .bind(id)
        .bind(caller.user_id())
        .bind(request.session_id)
        .bind(request.organization_id)
        .bind(action.as_str())
        .bind(request_key)
        .bind(expires_at_unix as f64),
    )
    .await?;
    // The challenge is sealed for this request, so a stored row is this
    // request's own: a retry shows it.
    let expires_in: Option<(i64,)> = tx
        .fetch_optional(
            sqlx::query_as(
                "SELECT floor(extract(epoch FROM expires_at - clock_timestamp()))::bigint \
                 FROM shared.step_up_results WHERE id = $1",
            )
            .bind(id),
        )
        .await?;
    let Some((expires_in,)) = expires_in.filter(|(seconds,)| *seconds > 0) else {
        return Ok(Err(StepUpRefusal::ChallengeExpired));
    };
    tx.commit().await?;
    Ok(Ok(SteppedUp {
        step_up_id: id,
        expires_in,
    }))
}
