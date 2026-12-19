//! Cashier sessions (04 §8.0.2–8.0.4; POS-01): a member signs in at an
//! enrolled terminal with their own session (ADR-018 at its safe default:
//! no PIN), the terminal signs a challenge, and the session gets a token of
//! its own. R-10 (one cashier per till session) is checked through retail's
//! `till_session_v1`.

use std::time::{SystemTime, UNIX_EPOCH};

use scanpay_tx::{
    Audit, Cashier, Command, CommandError, CommandTx, Completed, Decision, Fingerprint, Outcome,
    ReadTx, SignedIn, SystemCommand, domain::Shared,
};
use scanpay_types::{IdempotencyKey, OrganizationId, new_id};
use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;

use crate::domain::{
    auth::{AuthKey, DeviceKey},
    cashier::{CashierChallenge, CashierToken},
};

/// DEC-31: Owner, Manager and Cashier operate tills.
const OPERATE: &str = "till.operate";

/// DEC-31: Owner and Manager manage tills and their sessions.
const MANAGE: &str = "till.manage";

/// A started session: the command's stored outcome and, for a success, the
/// token, derived again from the server key (it is never stored).
#[derive(Debug)]
pub struct Started {
    pub completed: Completed,
    pub token: Option<CashierToken>,
}

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or_default()
}

/// `start_cashier_session` (04 §8.0.4): permission `till.operate`,
/// sensitive (R-05). Stored refusals: `device_not_bound` (no such device in
/// the session's organization), `device_revoked`, `challenge_invalid`,
/// `challenge_expired`, `challenge_used`, and `till_session_open` when the
/// device's till has a live till session opened by someone else, unless the
/// caller holds `till.manage` (a takeover, audited as
/// `take_over_till_session`; decided 18 Dec 2026). The device's active
/// session, if any, ends as `replaced` (or `expired` if it had). The
/// session lasts 12 hours, or until 2 idle hours.
#[allow(clippy::too_many_arguments)]
pub async fn start_cashier_session(
    pool: &PgPool,
    signed_in: &SignedIn,
    key: IdempotencyKey,
    correlation_id: &str,
    device_id: Uuid,
    challenge: &str,
    signature: &[u8],
    auth_key: &AuthKey,
) -> Result<Started, CommandError> {
    let mut canonical = device_id.as_bytes().to_vec();
    canonical.extend_from_slice(format!("\n{challenge}\n").as_bytes());
    canonical.extend_from_slice(signature);
    let command = Command::new(
        "start_cashier_session",
        key,
        Fingerprint::new(1, &canonical),
        correlation_id,
    )
    .sensitive();
    let (user_id, user_session) = (signed_in.user_id(), signed_in.session_id());
    let (challenge, signature) = (challenge.to_owned(), signature.to_vec());
    let hash_key = auth_key.clone();
    let completed = CommandTx::run_member(
        pool,
        signed_in,
        OPERATE,
        command,
        |tx: &mut CommandTx<Shared>| {
            let (challenge, signature, hash_key) =
                (challenge.clone(), signature.clone(), hash_key.clone());
            Box::pin(async move {
                let device: Option<(String, Uuid, Vec<u8>)> = tx
                    .fetch_optional(
                        sqlx::query_as(
                            "SELECT status, till_ref, public_key FROM shared.devices \
                             WHERE id = $1 FOR UPDATE",
                        )
                        .bind(device_id),
                    )
                    .await?;
                let Some((status, till_id, public_key)) = device else {
                    return Ok(Decision::Refuse {
                        code: "device_not_bound",
                    });
                };
                if status != "active" {
                    return Ok(Decision::Refuse {
                        code: "device_revoked",
                    });
                }
                let device_key = DeviceKey::from_spki_der(&public_key).map_err(|_| {
                    sqlx::Error::Protocol("a stored device key does not parse".into())
                })?;
                let challenge_id = match CashierChallenge::verify(
                    &hash_key,
                    &challenge,
                    device_id,
                    &device_key,
                    &signature,
                    now_unix(),
                ) {
                    Ok(id) => id,
                    Err(err) => return Ok(Decision::Refuse { code: err.code() }),
                };

                // R-10: one cashier per till session; Owner or Manager may
                // take over to count and close.
                let opener: Option<(Uuid,)> = tx
                    .fetch_optional(
                        sqlx::query_as(
                            "SELECT opened_by_user_id FROM retail.till_session_v1 \
                             WHERE till_id = $1",
                        )
                        .bind(till_id),
                    )
                    .await?;
                let takeover = match opener {
                    Some((opener,)) if opener != user_id => {
                        let manages: bool = tx
                            .fetch_scalar(
                                sqlx::query_scalar(
                                    "SELECT EXISTS (SELECT 1 \
                                     FROM organization.member_permissions_v1 \
                                     WHERE user_id = $1 AND permission_code = 'till.manage' \
                                       AND membership_status = 'active')",
                                )
                                .bind(user_id),
                            )
                            .await?;
                        if !manages {
                            return Ok(Decision::Refuse {
                                code: "till_session_open",
                            });
                        }
                        true
                    }
                    _ => false,
                };

                let t_eval: String = tx
                    .fetch_scalar(sqlx::query_scalar("SELECT clock_timestamp()::text"))
                    .await?;
                tx.execute(
                    sqlx::query(
                        "UPDATE shared.cashier_sessions SET \
                         state = CASE WHEN expires_at <= $2::timestamptz \
                                        OR last_seen_at + interval '2 hours' <= $2::timestamptz \
                                      THEN 'expired' ELSE 'ended' END, \
                         ended_reason = CASE \
                             WHEN expires_at <= $2::timestamptz THEN 'max_age' \
                             WHEN last_seen_at + interval '2 hours' <= $2::timestamptz \
                                 THEN 'idle' \
                             ELSE 'replaced' END, \
                         ended_at = $2::timestamptz, version = version + 1 \
                         WHERE device_id = $1 AND state = 'active'",
                    )
                    .bind(device_id)
                    .bind(&t_eval),
                )
                .await?;
                let id = new_id();
                let token = CashierToken::derive(&hash_key, id);
                let expires_at: Option<(String,)> = tx
                    .fetch_optional(
                        sqlx::query_as(
                            "INSERT INTO shared.cashier_sessions \
                             (id, organization_id, device_id, till_ref, user_id, \
                              user_session_ref, challenge_id, token_hash, state, started_at, \
                              last_seen_at, expires_at, version) \
                             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, 'active', $9::timestamptz, \
                                     $9::timestamptz, $9::timestamptz + interval '12 hours', 1) \
                             ON CONFLICT (challenge_id) DO NOTHING \
                             RETURNING to_char(expires_at AT TIME ZONE 'UTC', \
                                               'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"')",
                        )
                        .bind(id)
                        .bind(tx.organization_id().as_uuid())
                        .bind(device_id)
                        .bind(till_id)
                        .bind(user_id)
                        .bind(user_session)
                        .bind(challenge_id)
                        .bind(token.hash().as_slice())
                        .bind(&t_eval),
                    )
                    .await?;
                let Some((expires_at,)) = expires_at else {
                    return Ok(Decision::Refuse {
                        code: "challenge_used",
                    });
                };
                let action = if takeover {
                    "take_over_till_session"
                } else {
                    "start_cashier_session"
                };
                Ok(Decision::Commit {
                    result: json!({
                        "cashier_session_id": id,
                        "device_id": device_id,
                        "till_id": till_id,
                        "expires_at": expires_at,
                        "takeover": takeover,
                    }),
                    audit: Audit::new(action, "cashier_session", id),
                    events: vec![],
                })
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
    Ok(Started { completed, token })
}

/// `end_cashier_session` (04 §8.0.4): the cashier signs out of their own
/// session, through the POS runner. A retry after it has ended is refused
/// `session_not_active` by the runner, because authorization comes before
/// the key (TX-8).
pub async fn end_cashier_session(
    pool: &PgPool,
    cashier: &Cashier,
    key: IdempotencyKey,
    correlation_id: &str,
) -> Result<Completed, CommandError> {
    let id = cashier.cashier_session_id();
    let command = Command::new(
        "end_cashier_session",
        key,
        Fingerprint::new(1, id.as_bytes()),
        correlation_id,
    );
    CommandTx::run_pos(
        pool,
        cashier,
        OPERATE,
        command,
        |tx: &mut CommandTx<Shared>| {
            Box::pin(async move {
                let ended = tx
                    .execute(
                        sqlx::query(
                            "UPDATE shared.cashier_sessions SET state = 'ended', \
                             ended_reason = 'signed_out', ended_at = clock_timestamp(), \
                             version = version + 1 WHERE id = $1 AND state = 'active'",
                        )
                        .bind(id),
                    )
                    .await?;
                if ended == 0 {
                    return Ok(Decision::Refuse {
                        code: "session_not_active",
                    });
                }
                Ok(Decision::Commit {
                    result: json!({ "cashier_session_id": id, "state": "ended" }),
                    audit: Audit::new("end_cashier_session", "cashier_session", id),
                    events: vec![],
                })
            })
        },
    )
    .await
}

/// One active cashier session, as an Owner or Manager lists it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, sqlx::FromRow)]
pub struct CashierSession {
    pub cashier_session_id: Uuid,
    pub device_id: Uuid,
    pub till_id: Uuid,
    pub user_id: Uuid,
    pub started_at: String,
    pub last_seen_at: String,
    pub expires_at: String,
    pub live: bool,
}

/// The session organization's active cashier sessions, newest first
/// (permission `till.manage`; decided by Mwapsam 19 Dec 2026). `live` is
/// false for one past its 12 hours or idle for 2 that no request has marked
/// expired yet. Bounded at 500 rows and unpaged, like devices.
pub async fn list_cashier_sessions(
    pool: &PgPool,
    signed_in: &SignedIn,
) -> Result<Vec<CashierSession>, CommandError> {
    let mut tx = ReadTx::<Shared>::begin_member(pool, signed_in, Some(MANAGE)).await?;
    let sessions = tx
        .fetch_all(sqlx::query_as(
            "SELECT id AS cashier_session_id, device_id, till_ref AS till_id, user_id, \
                    to_char(started_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"') \
                        AS started_at, \
                    to_char(last_seen_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"') \
                        AS last_seen_at, \
                    to_char(expires_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"') \
                        AS expires_at, \
                    (clock_timestamp() < expires_at \
                     AND clock_timestamp() < last_seen_at + interval '2 hours') AS live \
             FROM shared.cashier_sessions WHERE state = 'active' \
             ORDER BY started_at DESC, id LIMIT 500",
        ))
        .await?;
    tx.finish().await?;
    Ok(sessions)
}

/// `revoke_cashier_session` (04 §8.0.4; decided by Mwapsam 19 Dec 2026): an
/// Owner or Manager ends a cashier session in their organization, for
/// example for a lost terminal. Permission `till.manage`, sensitive.
/// Stored refusals: `cashier_session_not_found` (also another
/// organization's), `cashier_session_ended` (already ended). The session ends
/// `revoked`, reason `revoked`; the device stays enrolled.
pub async fn revoke_cashier_session(
    pool: &PgPool,
    signed_in: &SignedIn,
    key: IdempotencyKey,
    correlation_id: &str,
    cashier_session_id: Uuid,
) -> Result<Completed, CommandError> {
    let id = cashier_session_id;
    let command = Command::new(
        "revoke_cashier_session",
        key,
        Fingerprint::new(1, id.as_bytes()),
        correlation_id,
    )
    .sensitive()
    .target("cashier_session", id);
    CommandTx::run_member(
        pool,
        signed_in,
        MANAGE,
        command,
        |tx: &mut CommandTx<Shared>| {
            Box::pin(async move {
                let state: Option<(String,)> = tx
                    .fetch_optional(
                        sqlx::query_as(
                            "SELECT state FROM shared.cashier_sessions WHERE id = $1 FOR UPDATE",
                        )
                        .bind(id),
                    )
                    .await?;
                match state.as_ref().map(|(s,)| s.as_str()) {
                    None => {
                        return Ok(Decision::Refuse {
                            code: "cashier_session_not_found",
                        });
                    }
                    Some("active") => {}
                    Some(_) => {
                        return Ok(Decision::Refuse {
                            code: "cashier_session_ended",
                        });
                    }
                }
                tx.execute(
                    sqlx::query(
                        "UPDATE shared.cashier_sessions SET state = 'revoked', \
                         ended_reason = 'revoked', ended_at = clock_timestamp(), \
                         version = version + 1 WHERE id = $1",
                    )
                    .bind(id),
                )
                .await?;
                Ok(Decision::Commit {
                    result: json!({ "cashier_session_id": id, "state": "revoked" }),
                    audit: Audit::new("revoke_cashier_session", "cashier_session", id),
                    events: vec![],
                })
            })
        },
    )
    .await
}

/// `end_member_cashier_sessions`: a system command, run when shared consumes
/// one of organization's membership events, keyed by that event's id. Ends
/// `user`'s active cashier sessions in the organization (`revoked`, reason
/// `membership_changed`) unless they are an active member holding
/// `till.operate`; ending none is a success too.
pub async fn end_sessions_without_till_access(
    pool: &PgPool,
    organization_id: OrganizationId,
    event_id: Uuid,
    user_id: Uuid,
    correlation_id: &str,
) -> Result<Completed, CommandError> {
    let command = SystemCommand::new(
        "end_member_cashier_sessions",
        event_id,
        Fingerprint::new(1, user_id.as_bytes()),
        correlation_id,
    );
    CommandTx::run_system(
        pool,
        organization_id,
        command,
        move |tx: &mut CommandTx<Shared>| {
            Box::pin(async move {
                let operates: bool = tx
                    .fetch_scalar(
                        sqlx::query_scalar(
                            "SELECT EXISTS (SELECT 1 FROM organization.member_permissions_v1 \
                             WHERE user_id = $1 AND permission_code = 'till.operate' \
                               AND membership_status = 'active')",
                        )
                        .bind(user_id),
                    )
                    .await?;
                let ended = if operates {
                    0
                } else {
                    tx.execute(
                        sqlx::query(
                            "UPDATE shared.cashier_sessions SET state = 'revoked', \
                             ended_reason = 'membership_changed', ended_at = clock_timestamp(), \
                             version = version + 1 WHERE user_id = $1 AND state = 'active'",
                        )
                        .bind(user_id),
                    )
                    .await?
                };
                Ok(Decision::Commit {
                    result: json!({ "user_id": user_id, "ended": ended }),
                    audit: Audit::new("end_member_cashier_sessions", "user", user_id),
                    events: vec![],
                })
            })
        },
    )
    .await
}
