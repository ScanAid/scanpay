//! PIN sign-in at a shared till (slice 1; ADR-018 decided by Mwapsam
//! 26 Dec 2026, its details 27 Dec 2026): one 4-digit PIN per person, set
//! by them from a fresh full sign-in; a till proves itself with a challenge
//! it signs with its enrolled key; five wrong PINs lock only that PIN; ten
//! wrong PINs on one till within 15 minutes pause its PIN sign-ins for 15
//! minutes. A PIN, its hash and the pepper are never logged or audited.

use std::time::{SystemTime, UNIX_EPOCH};

use scanpay_tx::{
    Audit, AuthTx, Cashier, Command, CommandError, CommandTx, Completed, Decision, Fingerprint,
    Outcome, ReadTx, SignedIn, Terminal, domain::Shared,
};
use scanpay_types::{IdempotencyKey, OrganizationId};
use serde::Serialize;
use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;

use super::cashier::{Started, open_session};
use crate::domain::{
    auth::{AuthKey, DeviceKey},
    cashier::{CashierChallenge, CashierToken},
    pin::{FRESH_SIGN_IN, Pin, PinPepper},
};

/// DEC-31: Owner, Manager and Cashier operate tills.
const OPERATE: &str = "till.operate";

/// A till's sign-in list holds at most this many people.
const LIST_LIMIT: i64 = 200;

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or_default()
}

/// `set_pin`: the caller sets or changes their own PIN, within
/// [`FRESH_SIGN_IN`] of signing in with an SMS code (`fresh_sign_in_required`
/// otherwise, stored). An easy PIN is refused `pin_too_easy` before the key.
/// Setting a PIN clears its count and its lock. Belongs to no organization:
/// one PIN per person.
pub async fn set_pin(
    pool: &PgPool,
    signed_in: &SignedIn,
    key: IdempotencyKey,
    correlation_id: &str,
    pin: &Pin,
    pepper: &PinPepper,
    auth_key: &AuthKey,
) -> Result<Completed, CommandError> {
    if pin.is_easy() {
        return Err(CommandError::Refused("pin_too_easy"));
    }
    let command = Command::new(
        "set_pin",
        key,
        Fingerprint::new(1, &pin.fingerprint(auth_key)),
        correlation_id,
    )
    .sensitive();
    let hash = pepper.hash(pin);
    let (user_id, session_id) = (signed_in.user_id(), signed_in.session_id());
    let fresh_seconds = FRESH_SIGN_IN.as_secs() as i64;
    CommandTx::run_platform(
        pool,
        signed_in,
        command,
        move |tx: &mut CommandTx<Shared>| {
            let hash = hash.clone();
            Box::pin(async move {
                let fresh: bool = tx
                    .fetch_scalar(
                        sqlx::query_scalar(
                            "SELECT coalesce(min(s.created_at) \
                                 > clock_timestamp() - make_interval(secs => $2), false) \
                             FROM shared.user_sessions s \
                             WHERE s.family_id = (SELECT family_id FROM shared.user_sessions \
                                                  WHERE id = $1)",
                        )
                        .bind(session_id)
                        .bind(fresh_seconds as f64),
                    )
                    .await?;
                if !fresh {
                    return Ok(Decision::Refuse {
                        code: "fresh_sign_in_required",
                    });
                }
                let set_at: String = tx
                    .fetch_scalar(
                        sqlx::query_scalar(
                            "INSERT INTO shared.member_pins \
                             (user_id, pin_hash, set_at, failed_attempts, locked_at, version) \
                             VALUES ($1, $2, clock_timestamp(), 0, NULL, 1) \
                             ON CONFLICT (user_id) DO UPDATE SET pin_hash = excluded.pin_hash, \
                                 set_at = excluded.set_at, failed_attempts = 0, \
                                 locked_at = NULL, version = shared.member_pins.version + 1 \
                             RETURNING to_char(set_at AT TIME ZONE 'UTC', \
                                               'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"')",
                        )
                        .bind(user_id)
                        .bind(&hash),
                    )
                    .await?;
                Ok(Decision::Commit {
                    result: json!({ "pin_set_at": set_at }),
                    audit: Audit::new("set_pin", "member_pin", user_id),
                    events: vec![],
                })
            })
        },
    )
    .await
}

/// Someone who may sign in at a till.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SignInMember {
    pub user_id: Uuid,
    pub display_name: Option<String>,
    pub role_code: String,
    pub pin_set: bool,
    pub pin_locked: bool,
    /// Whether the till's branch is their home branch (never a limit).
    pub home_branch: bool,
}

/// A till that proved itself: its organization and its till.
struct ProvenTill {
    organization_id: OrganizationId,
    till_id: Uuid,
}

/// Checks the device is an active terminal and signed this challenge. Not
/// stored: nothing is keyed yet. The challenge is used up only when a
/// session starts.
async fn prove_till(
    tx: &mut AuthTx,
    auth_key: &AuthKey,
    device_id: Uuid,
    challenge: &str,
    signature: &[u8],
) -> Result<ProvenTill, CommandError> {
    let device: Option<(Uuid, String, Vec<u8>, Uuid)> = tx
        .fetch_optional(
            sqlx::query_as(
                "SELECT organization_id, status, public_key, till_ref \
                 FROM shared.terminal_device($1)",
            )
            .bind(device_id),
        )
        .await?;
    let Some((organization_id, status, public_key, till_id)) = device else {
        return Err(CommandError::Refused("device_not_bound"));
    };
    if status != "active" {
        return Err(CommandError::Refused("device_revoked"));
    }
    let device_key = DeviceKey::from_spki_der(&public_key)
        .map_err(|_| sqlx::Error::Protocol("a stored device key does not parse".into()))?;
    CashierChallenge::verify(
        auth_key,
        challenge,
        device_id,
        &device_key,
        signature,
        now_unix(),
    )
    .map_err(|err| CommandError::Refused(err.code()))?;
    let organization_id = OrganizationId::try_from(organization_id)
        .map_err(|_| sqlx::Error::Protocol("a device has no organization".into()))?;
    Ok(ProvenTill {
        organization_id,
        till_id,
    })
}

/// `sign_in_list`: who may sign in at this till, from its own signed
/// challenge: every active member who can operate tills, those whose home
/// branch is the till's first, then by name. Refusals: `device_not_bound`,
/// `device_revoked`, and the challenge's own.
pub async fn sign_in_list(
    pool: &PgPool,
    auth_key: &AuthKey,
    device_id: Uuid,
    challenge: &str,
    signature: &[u8],
) -> Result<Vec<SignInMember>, CommandError> {
    let mut auth = AuthTx::begin(pool).await?;
    let till = prove_till(&mut auth, auth_key, device_id, challenge, signature).await?;
    auth.commit().await?;

    let mut tx = ReadTx::<Shared>::begin_device(pool, till.organization_id).await?;
    let rows: Vec<(Uuid, Option<String>, String, bool)> = tx
        .fetch_all(
            sqlx::query_as(
                "SELECT p.user_id, u.display_name, p.role_code, \
                        coalesce(h.home_branch_id = t.branch_ref, false) AS home \
                 FROM organization.member_permissions_v1 p \
                 JOIN shared.users u ON u.id = p.user_id AND u.status = 'active' \
                 LEFT JOIN organization.member_home_branch_v1 h ON h.user_id = p.user_id \
                 LEFT JOIN retail.till_v1 t ON t.id = $1 \
                 WHERE p.permission_code = 'till.operate' AND p.membership_status = 'active' \
                 ORDER BY home DESC, u.display_name, p.user_id \
                 LIMIT $2",
            )
            .bind(till.till_id)
            .bind(LIST_LIMIT),
        )
        .await?;
    let users: Vec<Uuid> = rows.iter().map(|r| r.0).collect();
    let pins: Vec<(Uuid, bool)> = tx
        .fetch_all(sqlx::query_as("SELECT user_id, locked FROM shared.pin_states($1)").bind(&users))
        .await?;
    tx.finish().await?;
    Ok(rows
        .into_iter()
        .map(|(user_id, display_name, role_code, home_branch)| {
            let pin = pins.iter().find(|(id, _)| *id == user_id);
            SignInMember {
                user_id,
                display_name,
                role_code,
                pin_set: pin.is_some(),
                pin_locked: pin.is_some_and(|(_, locked)| *locked),
                home_branch,
            }
        })
        .collect())
}

/// What a till sends to start a PIN session.
pub struct PinAttempt<'a> {
    pub device_id: Uuid,
    pub challenge: &'a str,
    pub signature: &'a [u8],
    pub user_id: Uuid,
    pub pin: &'a Pin,
}

/// A PIN session started (or its stored refusal), or the till paused.
#[derive(Debug)]
pub enum PinSignIn {
    Started(Started),
    /// Ten wrong PINs on this till within 15 minutes: try again after this
    /// many seconds.
    Paused {
        retry_after: i32,
    },
}

/// `start_pin_session`: a member starts a cashier session at a till with
/// their PIN. The PIN is checked, and counted, in its own transaction
/// before the command, so a wrong PIN's count stands (refused, not stored):
/// `pin_invalid` (a wrong PIN, or someone who can't operate tills in the
/// till's organization, counted on the till only), `pin_locked`,
/// `pin_not_set`, the device's and the challenge's refusals; or the till is
/// paused. Then the command runs as that member (`till.operate`) and opens
/// the session as `start_cashier_session` does, with stored refusals
/// `challenge_used` and `till_session_open`.
pub async fn start_pin_session(
    pool: &PgPool,
    auth_key: &AuthKey,
    pepper: &PinPepper,
    key: IdempotencyKey,
    correlation_id: &str,
    attempt: &PinAttempt<'_>,
) -> Result<PinSignIn, CommandError> {
    let PinAttempt {
        device_id,
        challenge,
        signature,
        user_id,
        pin,
    } = *attempt;
    let mut auth = AuthTx::begin(pool).await?;
    let till = prove_till(&mut auth, auth_key, device_id, challenge, signature).await?;
    auth.act_as_user(user_id).await?;
    auth.enter_organization(till.organization_id).await?;
    if let Some(retry_after) = verify(auth, pepper, device_id, user_id, pin).await? {
        return Ok(PinSignIn::Paused { retry_after });
    }

    let mut canonical = device_id.as_bytes().to_vec();
    canonical.extend_from_slice(format!("\n{challenge}\n").as_bytes());
    canonical.extend_from_slice(signature);
    canonical.extend_from_slice(user_id.as_bytes());
    canonical.extend_from_slice(&pin.fingerprint(auth_key));
    let command = Command::new(
        "start_pin_session",
        key,
        Fingerprint::new(1, &canonical),
        correlation_id,
    )
    .sensitive();
    let terminal = Terminal::after_pin_check(till.organization_id, device_id, user_id);
    let (challenge, signature) = (challenge.to_owned(), signature.to_vec());
    let hash_key = auth_key.clone();
    let completed = CommandTx::run_terminal(
        pool,
        &terminal,
        OPERATE,
        command,
        |tx: &mut CommandTx<Shared>| {
            let (challenge, signature, hash_key) =
                (challenge.clone(), signature.clone(), hash_key.clone());
            Box::pin(async move {
                open_session(
                    tx, device_id, &challenge, &signature, &hash_key, user_id, None,
                )
                .await
            })
        },
    )
    .await?;
    let token = match &completed.outcome {
        Outcome::Succeeded(result) => result["cashier_session_id"]
            .as_str()
            .and_then(|id| id.parse().ok())
            .map(|id| CashierToken::derive(auth_key, id)),
        Outcome::Refused(_) => None,
    };
    Ok(PinSignIn::Started(Started { completed, token }))
}

/// What [`check_at_till`] found: the member's PIN checked out, or the till is
/// paused for `retry_after` seconds.
#[derive(Debug)]
pub enum PinCheck {
    Checked(Terminal),
    Paused { retry_after: i32 },
}

/// Slice 2 (ADR-018): `user_id`'s PIN given at the till where `cashier` is
/// signed in, so that a command of theirs runs there, once, through
/// [`CommandTx::run_terminal`] with the returned [`Terminal`]. Checked and
/// counted exactly as a PIN sign-in is, on that till: someone who can't
/// operate tills here is `pin_invalid`; then `pin_not_set`, `pin_locked` or
/// `pin_invalid`, the fifth wrong in a row locking the PIN only. The runner
/// still checks the cashier session, the membership and the command's
/// permission inside its transaction.
pub async fn check_at_till(
    pool: &PgPool,
    pepper: &PinPepper,
    cashier: &Cashier,
    user_id: Uuid,
    pin: &Pin,
) -> Result<PinCheck, CommandError> {
    let mut auth = AuthTx::begin(pool).await?;
    auth.act_as_user(user_id).await?;
    auth.enter_organization(cashier.organization_id()).await?;
    Ok(
        match verify(auth, pepper, cashier.device_id(), user_id, pin).await? {
            Some(retry_after) => PinCheck::Paused { retry_after },
            None => PinCheck::Checked(Terminal::at_till(cashier, user_id)),
        },
    )
}

/// Checks `user_id`'s PIN on `device_id` and records the try, in `auth` (with
/// the user and organization context set), then commits it, so a wrong PIN
/// counts even though the command never runs. `Some(seconds)` while the till
/// is paused; a refusal for a PIN that doesn't check out.
async fn verify(
    mut auth: AuthTx,
    pepper: &PinPepper,
    device_id: Uuid,
    user_id: Uuid,
    pin: &Pin,
) -> Result<Option<i32>, CommandError> {
    let (outcome, hash, retry_after): (String, Option<String>, Option<i32>) = auth
        .fetch_optional(
            sqlx::query_as("SELECT outcome, pin_hash, retry_after FROM shared.pin_check($1, $2)")
                .bind(device_id)
                .bind(user_id),
        )
        .await?
        .ok_or_else(|| sqlx::Error::Protocol("pin_check returned nothing".into()))?;
    if outcome == "paused" {
        auth.commit().await?;
        return Ok(Some(retry_after.unwrap_or(1).max(1)));
    }
    let operates: bool = auth
        .fetch_scalar(
            sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM organization.member_permissions_v1 \
                 WHERE user_id = $1 AND permission_code = 'till.operate' \
                   AND membership_status = 'active')",
            )
            .bind(user_id),
        )
        .await?;
    if !operates {
        auth.fetch_scalar(
            sqlx::query_scalar::<_, String>("SELECT shared.pin_record($1, NULL, false)")
                .bind(device_id),
        )
        .await?;
        auth.commit().await?;
        return Err(CommandError::Refused("pin_invalid"));
    }
    let refusal = match (outcome.as_str(), hash) {
        ("not_set", _) => Some("pin_not_set"),
        ("locked", _) => Some("pin_locked"),
        ("check", Some(hash)) => {
            let ok = pepper.verify(pin, &hash);
            let recorded: String = auth
                .fetch_scalar(
                    sqlx::query_scalar("SELECT shared.pin_record($1, $2, $3)")
                        .bind(device_id)
                        .bind(user_id)
                        .bind(ok),
                )
                .await?;
            match recorded.as_str() {
                "ok" => None,
                "locked" => Some("pin_locked"),
                _ => Some("pin_invalid"),
            }
        }
        _ => return Err(sqlx::Error::Protocol("unexpected pin_check outcome".into()).into()),
    };
    auth.commit().await?;
    match refusal {
        Some(code) => Err(CommandError::Refused(code)),
        None => Ok(None),
    }
}

/// What a till sends to unlock someone's PIN.
pub struct UnlockAttempt<'a> {
    pub device_id: Uuid,
    pub challenge: &'a str,
    pub signature: &'a [u8],
    /// The Manager or Owner unlocking it, and their PIN.
    pub approver_user_id: Uuid,
    pub pin: &'a Pin,
    /// Whose locked PIN.
    pub locked_user_id: Uuid,
}

/// A PIN unlocked (or its stored refusal), or the till paused.
#[derive(Debug)]
pub enum PinUnlock {
    Done(Completed),
    Paused { retry_after: i32 },
}

/// `unlock_pin` (slice 2 part 3; rules decided by Mwapsam 27 Dec 2026): at a
/// connected till, with nobody signed in, a Manager or Owner gives their own
/// PIN to unlock another member's locked PIN. The till proves itself with its
/// signed challenge and the approver's PIN is checked and counted as at a
/// sign-in (`pin_invalid`, `pin_locked`, `pin_not_set`, or the till paused);
/// no cashier session is needed. The command then runs as the approver
/// (`till.manage`, so a Cashier is `not_permitted`), audited with the device.
/// Stored refusals: `own_pin` (nobody unlocks their own), `not_permitted`
/// (only an Owner unlocks an Owner, so a sole Owner sets a new PIN from their
/// own phone instead), `member_not_found` and `pin_not_locked`. The PIN and
/// the challenge are not in the fingerprint: a retry with a new challenge and
/// the PIN typed again replays.
pub async fn unlock_pin(
    pool: &PgPool,
    auth_key: &AuthKey,
    pepper: &PinPepper,
    key: IdempotencyKey,
    correlation_id: &str,
    attempt: &UnlockAttempt<'_>,
) -> Result<PinUnlock, CommandError> {
    let UnlockAttempt {
        device_id,
        challenge,
        signature,
        approver_user_id,
        pin,
        locked_user_id,
    } = *attempt;
    let mut auth = AuthTx::begin(pool).await?;
    let till = prove_till(&mut auth, auth_key, device_id, challenge, signature).await?;
    auth.act_as_user(approver_user_id).await?;
    auth.enter_organization(till.organization_id).await?;
    if let Some(retry_after) = verify(auth, pepper, device_id, approver_user_id, pin).await? {
        return Ok(PinUnlock::Paused { retry_after });
    }

    let mut canonical = device_id.as_bytes().to_vec();
    canonical.extend_from_slice(approver_user_id.as_bytes());
    canonical.extend_from_slice(locked_user_id.as_bytes());
    let command = Command::new(
        "unlock_pin",
        key,
        Fingerprint::new(1, &canonical),
        correlation_id,
    )
    .sensitive();
    let terminal = Terminal::after_pin_check(till.organization_id, device_id, approver_user_id);
    let completed = CommandTx::run_terminal(
        pool,
        &terminal,
        "till.manage",
        command,
        move |tx: &mut CommandTx<Shared>| {
            Box::pin(async move {
                if locked_user_id == approver_user_id {
                    return Ok(Decision::Refuse { code: "own_pin" });
                }
                let (target_owner, approver_owner): (bool, bool) = tx
                    .fetch_optional(
                        sqlx::query_as(
                            "SELECT \
                               EXISTS (SELECT 1 FROM organization.member_permissions_v1 \
                                       WHERE user_id = $1 AND role_code = 'owner' \
                                         AND membership_status = 'active'), \
                               EXISTS (SELECT 1 FROM organization.member_permissions_v1 \
                                       WHERE user_id = $2 AND role_code = 'owner' \
                                         AND membership_status = 'active')",
                        )
                        .bind(locked_user_id)
                        .bind(approver_user_id),
                    )
                    .await?
                    .unwrap_or_default();
                if target_owner && !approver_owner {
                    return Ok(Decision::Refuse {
                        code: "not_permitted",
                    });
                }
                let outcome: String = tx
                    .fetch_scalar(
                        sqlx::query_scalar("SELECT shared.pin_unlock($1)").bind(locked_user_id),
                    )
                    .await?;
                match outcome.as_str() {
                    "unlocked" => Ok(Decision::Commit {
                        result: json!({ "user_id": locked_user_id, "pin_locked": false }),
                        audit: Audit::new("unlock_pin", "member_pin", locked_user_id),
                        events: vec![],
                    }),
                    "own_pin" => Ok(Decision::Refuse { code: "own_pin" }),
                    "not_member" => Ok(Decision::Refuse {
                        code: "member_not_found",
                    }),
                    _ => Ok(Decision::Refuse {
                        code: "pin_not_locked",
                    }),
                }
            })
        },
    )
    .await?;
    Ok(PinUnlock::Done(completed))
}
