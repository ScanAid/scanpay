//! Sign-in flows (05 §4; 02 §2): request a code, verify it and enroll the
//! device, refresh a session, select an organization. Each runs in one
//! `AuthTx`: lookups through the `shared_auth` functions, then writes as the
//! user they found (ADR-017 A2).
//!
//! Sign-in writes no audit record or event: both need an organization, and a
//! signed-in user has none until `select_organization`, which issues a
//! session and changes nothing else, so it writes none either. The new-device
//! notification (05 §4 Enrollment) comes in a later slice.

use scanpay_tx::{AuthTx, SignedIn};
use scanpay_types::{OrganizationId, PhoneE164, new_id};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use uuid::Uuid;

use crate::domain::auth::{
    ACCESS_VALID_FOR, AuthKey, DeviceKey, OTP_VALID_FOR, OtpCode, REFRESH_VALID_FOR, new_token,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OtpRequest {
    /// A challenge is stored for every number alike; the code is delivered
    /// only when `deliver` (a known number, or one holding an invitation, a
    /// staff invitation or a founding claim: closed sign-up, slice 1a). The
    /// caller answers both the same way.
    Issued { challenge_id: Uuid, deliver: bool },
    /// A code for this phone in the last 60 seconds.
    Cooldown,
    /// Five codes for this phone in the last hour.
    RateLimited,
}

/// Stores a challenge for `code`, for any number, so limits and answers are
/// the same for all. The caller sends the code only after this commits
/// (R-09: no external effect inside a transaction), and only when told to.
pub async fn request_otp(
    pool: &PgPool,
    key: &AuthKey,
    phone: &PhoneE164,
    code: &OtpCode,
) -> Result<OtpRequest, sqlx::Error> {
    let challenge_id = new_id();
    let mut tx = AuthTx::begin(pool).await?;
    let status: String = tx
        .fetch_scalar(
            sqlx::query_scalar(
                "SELECT shared.request_otp($1, $2, $3, $4::bigint * interval '1 second')",
            )
            .bind(challenge_id)
            .bind(key.phone_hash(phone).as_slice())
            .bind(key.code_hash(challenge_id, code).as_slice())
            .bind(seconds(OTP_VALID_FOR)),
        )
        .await?;
    let deliver = status == "issued" && may_sign_in(&mut tx, phone).await?;
    tx.commit().await?;
    Ok(match status.as_str() {
        "issued" => OtpRequest::Issued {
            challenge_id,
            deliver,
        },
        "cooldown" => OtpRequest::Cooldown,
        _ => OtpRequest::RateLimited,
    })
}

/// A verified code plus the device's key and its proof of possession: a
/// DER signature of `enrollment_message(challenge_id)`.
pub struct Enrollment<'a> {
    pub challenge_id: Uuid,
    pub phone: &'a PhoneE164,
    pub code: &'a OtpCode,
    pub device_key: &'a DeviceKey,
    pub proof: &'a [u8],
    /// Validated by `domain::auth::display_name`; used only for a new user,
    /// who must give one.
    pub display_name: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignInRefusal {
    /// Wrong, expired, used or unknown: one answer, so nothing is learned.
    OtpInvalid,
    /// Five wrong attempts on this challenge.
    OtpLocked,
    /// The key isn't P-256 or the proof doesn't verify. The code is untouched.
    DeviceKeyInvalid,
    /// The number belongs to a held or closed user.
    AccountUnavailable,
    /// The code is right and the number may become a user, but no name was
    /// given. Nothing is kept: the same code works again with a name.
    DisplayNameRequired,
}

impl SignInRefusal {
    /// The API refusal code (05 §2).
    pub fn code(self) -> &'static str {
        match self {
            Self::OtpInvalid => "otp_invalid",
            Self::OtpLocked => "otp_locked",
            Self::DeviceKeyInvalid => "device_key_invalid",
            Self::AccountUnavailable => "account_unavailable",
            Self::DisplayNameRequired => "display_name_required",
        }
    }
}

/// A newly issued session. The tokens are returned once and stored only as
/// hashes. Sign-in issues one with no organization; the client calls
/// `select_organization` next, and a refresh keeps the session's organization.
#[derive(Debug)]
pub struct Session {
    pub user_id: Uuid,
    pub session_id: Uuid,
    pub organization_id: Option<OrganizationId>,
    pub new_user: bool,
    pub access_token: String,
    pub access_expires_in: i64,
    pub refresh_token: String,
    pub refresh_expires_in: i64,
}

/// Verifies the code, creates the user if the number is new and may sign up
/// (an invitation, staff invitation or founding claim; otherwise
/// `OtpInvalid`, as for a wrong code), registers the device key and issues a
/// session, in one transaction. A wrong code's attempt is committed even
/// though sign-in is refused; a missing name rolls everything back.
pub async fn verify_otp_and_enroll(
    pool: &PgPool,
    key: &AuthKey,
    enrollment: &Enrollment<'_>,
) -> Result<Result<Session, SignInRefusal>, sqlx::Error> {
    if enrollment
        .device_key
        .verify_enrollment(enrollment.challenge_id, enrollment.proof)
        .is_err()
    {
        return Ok(Err(SignInRefusal::DeviceKeyInvalid));
    }

    let mut tx = AuthTx::begin(pool).await?;
    let verified: String = tx
        .fetch_scalar(
            sqlx::query_scalar("SELECT shared.verify_otp($1, $2, $3)")
                .bind(enrollment.challenge_id)
                .bind(key.phone_hash(enrollment.phone).as_slice())
                .bind(
                    key.code_hash(enrollment.challenge_id, enrollment.code)
                        .as_slice(),
                ),
        )
        .await?;
    if verified != "verified" {
        tx.commit().await?;
        return Ok(Err(if verified == "locked" {
            SignInRefusal::OtpLocked
        } else {
            SignInRefusal::OtpInvalid
        }));
    }

    let found: Option<(Uuid, String)> = tx
        .fetch_optional(
            sqlx::query_as("SELECT user_id, status FROM shared.user_by_phone($1)")
                .bind(enrollment.phone.as_str()),
        )
        .await?;
    let (user_id, new_user) = match found {
        Some((user_id, status)) if status == "active" => {
            tx.act_as_user(user_id).await?;
            // Held until this ends: if ScanPay staff moved the account to
            // another number meanwhile (slice S), this one signs nobody in.
            let still_theirs: Option<(i32,)> = tx
                .fetch_optional(
                    sqlx::query_as(
                        "SELECT 1 FROM shared.user_identifiers \
                         WHERE user_id = $1 AND kind = 'phone' AND value_e164 = $2 \
                           AND verified_at IS NOT NULL FOR KEY SHARE",
                    )
                    .bind(user_id)
                    .bind(enrollment.phone.as_str()),
                )
                .await?;
            if still_theirs.is_none() {
                tx.commit().await?;
                return Ok(Err(SignInRefusal::OtpInvalid));
            }
            (user_id, false)
        }
        Some(_) => {
            // The code stays used.
            tx.commit().await?;
            return Ok(Err(SignInRefusal::AccountUnavailable));
        }
        None if !may_sign_in(&mut tx, enrollment.phone).await? => {
            // The code stays used, as for a held user.
            tx.commit().await?;
            return Ok(Err(SignInRefusal::OtpInvalid));
        }
        None if enrollment.display_name.is_none() => {
            // Rolled back: the code is not used.
            drop(tx);
            return Ok(Err(SignInRefusal::DisplayNameRequired));
        }
        None => {
            let user_id = new_id();
            tx.act_as_user(user_id).await?;
            tx.execute(
                sqlx::query(
                    "INSERT INTO shared.users (id, display_name, status, created_at, version) \
                     VALUES ($1, $2, 'active', clock_timestamp(), 1)",
                )
                .bind(user_id)
                .bind(enrollment.display_name.as_deref()),
            )
            .await?;
            tx.execute(
                sqlx::query(
                    "INSERT INTO shared.user_identifiers \
                     (user_id, kind, value_e164, verified_at, created_at) \
                     VALUES ($1, 'phone', $2, clock_timestamp(), clock_timestamp())",
                )
                .bind(user_id)
                .bind(enrollment.phone.as_str()),
            )
            .await?;
            (user_id, true)
        }
    };

    let credential_id = new_id();
    tx.execute(
        sqlx::query(
            "INSERT INTO shared.user_credentials (id, user_id, kind, public_key, created_at) \
             VALUES ($1, $2, 'device_key', $3, clock_timestamp())",
        )
        .bind(credential_id)
        .bind(user_id)
        .bind(enrollment.device_key.spki_der()),
    )
    .await?;
    let session = issue_session(&mut tx, user_id, credential_id, None, None, new_user).await?;
    tx.commit().await?;
    Ok(Ok(session))
}

/// Whether `phone` may get a sign-in code and become a user (closed sign-up;
/// `shared.phone_may_sign_in`).
async fn may_sign_in(tx: &mut AuthTx, phone: &PhoneE164) -> Result<bool, sqlx::Error> {
    tx.fetch_scalar(sqlx::query_scalar("SELECT shared.phone_may_sign_in($1)").bind(phone.as_str()))
        .await
}

/// Rotates a live refresh token: the old session is marked rotated and a new
/// one is issued in the same family, with the same device, organization and
/// family expiry (30 days from sign-in, not from each refresh). A spent
/// token is reuse: the whole family is revoked. Every refusal is `None`.
pub async fn refresh_session(
    pool: &PgPool,
    refresh_token: &str,
) -> Result<Option<Session>, sqlx::Error> {
    let mut tx = AuthTx::begin(pool).await?;
    let found: Option<(Uuid, Uuid)> = tx
        .fetch_optional(
            sqlx::query_as("SELECT session_id, user_id FROM shared.session_by_refresh_token($1)")
                .bind(token_hash(refresh_token).as_slice()),
        )
        .await?;
    let Some((session_id, user_id)) = found else {
        return Ok(None);
    };
    tx.act_as_user(user_id).await?;

    // Locked, so a concurrent refresh of the same token waits here and then
    // sees it spent.
    let (credential_id, organization_id, family_id, spent, live): (
        Uuid,
        Option<Uuid>,
        Uuid,
        bool,
        bool,
    ) = tx
        .fetch_optional(
            sqlx::query_as(
                "SELECT device_credential_id, organization_id, family_id, \
                        rotated_at IS NOT NULL OR revoked_at IS NOT NULL, \
                        expires_at > clock_timestamp() \
                 FROM shared.user_sessions WHERE id = $1 FOR UPDATE",
            )
            .bind(session_id),
        )
        .await?
        .ok_or(sqlx::Error::RowNotFound)?;

    if spent {
        tx.execute(
            sqlx::query(
                "UPDATE shared.user_sessions SET revoked_at = clock_timestamp() \
                 WHERE family_id = $1 AND revoked_at IS NULL",
            )
            .bind(family_id),
        )
        .await?;
        tx.commit().await?;
        tracing::warn!(
            target: "security",
            %family_id,
            "refresh token reused; session family revoked"
        );
        return Ok(None);
    }
    if !live {
        return Ok(None);
    }
    let allowed: Option<(bool,)> = tx
        .fetch_optional(
            sqlx::query_as(
                "SELECT u.status = 'active' AND c.revoked_at IS NULL \
                 FROM shared.users u JOIN shared.user_credentials c ON c.user_id = u.id \
                 WHERE u.id = $1 AND c.id = $2",
            )
            .bind(user_id)
            .bind(credential_id),
        )
        .await?;
    if allowed != Some((true,)) {
        return Ok(None);
    }

    tx.execute(
        sqlx::query("UPDATE shared.user_sessions SET rotated_at = clock_timestamp() WHERE id = $1")
            .bind(session_id),
    )
    .await?;
    let session = issue_session(
        &mut tx,
        user_id,
        credential_id,
        organization_id,
        Some((family_id, session_id)),
        false,
    )
    .await?;
    tx.commit().await?;
    Ok(Some(session))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelectRefusal {
    /// Not a member of the organization, or no such organization: one
    /// answer, so existence isn't revealed.
    NotPermitted,
    /// A member, but suspended.
    MembershipInactive,
    /// A member of an organization that is suspended or closed.
    OrganizationInactive,
    /// The calling session ended after it was authenticated.
    Unauthenticated,
}

impl SelectRefusal {
    /// The API refusal code (04 §8.0.4; 05 §2).
    pub fn code(self) -> &'static str {
        match self {
            Self::NotPermitted => "not_permitted",
            Self::MembershipInactive => "membership_inactive",
            Self::OrganizationInactive => "organization_inactive",
            Self::Unauthenticated => "unauthenticated",
        }
    }
}

/// `select_organization` (R-01): a live member of an active organization gets
/// a new session bound to it, in the calling session's family and with its
/// expiry. The calling session is left as it was, so a retry only issues
/// another session (decided 18 Dec 2026). The membership is read through
/// organization's `member_permissions_v1`, which shows live members only.
pub async fn select_organization(
    pool: &PgPool,
    caller: &SignedIn,
    organization_id: OrganizationId,
) -> Result<Result<Session, SelectRefusal>, sqlx::Error> {
    let user_id = caller.user_id();
    let mut tx = AuthTx::begin(pool).await?;
    tx.act_as_user(user_id).await?;
    let calling: Option<(Uuid, Uuid)> = tx
        .fetch_optional(
            sqlx::query_as(
                // Held, so a revocation waits for the new session and ends
                // it too, or is seen here.
                "SELECT device_credential_id, family_id FROM shared.user_sessions \
                 WHERE id = $1 AND rotated_at IS NULL AND revoked_at IS NULL \
                   AND expires_at > clock_timestamp() FOR SHARE",
            )
            .bind(caller.session_id()),
        )
        .await?;
    let Some((credential_id, family_id)) = calling else {
        return Ok(Err(SelectRefusal::Unauthenticated));
    };

    tx.enter_organization(organization_id).await?;
    let membership: Option<(String,)> = tx
        .fetch_optional(
            sqlx::query_as(
                "SELECT membership_status FROM organization.member_permissions_v1 \
                 WHERE user_id = $1 LIMIT 1",
            )
            .bind(user_id),
        )
        .await?;
    match membership.as_ref().map(|(status,)| status.as_str()) {
        None => return Ok(Err(SelectRefusal::NotPermitted)),
        Some("active") => {}
        Some(_) => return Ok(Err(SelectRefusal::MembershipInactive)),
    }
    let status: Option<(String,)> = tx
        .fetch_optional(
            sqlx::query_as("SELECT status FROM shared.organizations WHERE id = $1")
                .bind(organization_id.as_uuid()),
        )
        .await?;
    match status.as_ref().map(|(status,)| status.as_str()) {
        // A membership without its organization: refuse as unknown.
        None => return Ok(Err(SelectRefusal::NotPermitted)),
        Some("active") => {}
        Some(_) => return Ok(Err(SelectRefusal::OrganizationInactive)),
    }

    let session = issue_session(
        &mut tx,
        user_id,
        credential_id,
        Some(organization_id.as_uuid()),
        Some((family_id, caller.session_id())),
        false,
    )
    .await?;
    tx.commit().await?;
    Ok(Ok(session))
}

/// Inserts a session with new tokens. A refresh or `select_organization`
/// passes the family and the session it follows, whose expiry the new one
/// keeps; the access token never outlives it.
async fn issue_session(
    tx: &mut AuthTx,
    user_id: Uuid,
    credential_id: Uuid,
    organization_id: Option<Uuid>,
    replaces: Option<(Uuid, Uuid)>,
    new_user: bool,
) -> Result<Session, sqlx::Error> {
    let session_id = new_id();
    let (family_id, previous) = replaces.unzip();
    let (access_token, refresh_token) = (new_token(), new_token());
    let (access_expires_in, refresh_expires_in): (i64, i64) = tx
        .fetch_optional(
            sqlx::query_as(
                "INSERT INTO shared.user_sessions \
                 (id, user_id, device_credential_id, organization_id, access_token_hash, \
                  access_expires_at, refresh_token_hash, family_id, expires_at, created_at) \
                 SELECT $1, $2, $3, $4, $5, \
                        least(t.now + $6::bigint * interval '1 second', e.expires), \
                        $7, coalesce($8, $1), e.expires, t.now \
                 FROM (SELECT clock_timestamp() AS now) t, \
                      LATERAL (SELECT coalesce( \
                          (SELECT expires_at FROM shared.user_sessions WHERE id = $9), \
                          t.now + $10::bigint * interval '1 second') AS expires) e \
                 RETURNING extract(epoch FROM access_expires_at - created_at)::bigint, \
                           extract(epoch FROM expires_at - created_at)::bigint",
            )
            .bind(session_id)
            .bind(user_id)
            .bind(credential_id)
            .bind(organization_id)
            .bind(token_hash(&access_token).as_slice())
            .bind(seconds(ACCESS_VALID_FOR))
            .bind(token_hash(&refresh_token).as_slice())
            .bind(family_id)
            .bind(previous)
            .bind(seconds(REFRESH_VALID_FOR)),
        )
        .await?
        .ok_or(sqlx::Error::RowNotFound)?;
    Ok(Session {
        user_id,
        session_id,
        // A stored organization id is never nil.
        organization_id: organization_id.and_then(|id| OrganizationId::try_from(id).ok()),
        new_user,
        access_token,
        access_expires_in,
        refresh_token,
        refresh_expires_in,
    })
}

/// The stored form of an access or refresh token (matches
/// `scanpay_tx::AccessToken::hash`).
fn token_hash(token: &str) -> [u8; 32] {
    Sha256::digest(token.as_bytes()).into()
}

fn seconds(duration: std::time::Duration) -> i64 {
    i64::try_from(duration.as_secs()).expect("a configured duration fits in i64")
}
