//! Device enrollment (04 §8.0.2–8.0.4; R-06; slice 2b decided by Mwapsam
//! 27 Dec 2026): issuing a code for a till, shown with its branch's connect
//! reference; checking a code without using it; enrolling a terminal with
//! the reference and the code, its name and kind; revoking and listing
//! devices.

use std::net::IpAddr;

use scanpay_tx::{
    Audit, AuthTx, Command, CommandError, CommandTx, Completed, Decision, Fingerprint, Outcome,
    ReadTx, SignedIn, domain::Shared,
};
use scanpay_types::{IdempotencyKey, OrganizationId, new_id};
use serde::Serialize;
use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;

use crate::domain::{
    auth::{AuthKey, DeviceKey},
    device::{ConnectRef, DeviceName, EnrollmentCode, TerminalKind, address_hash},
};

/// DEC-31: Owner and Manager register and revoke devices and issue codes.
const MANAGE: &str = "device.manage";

/// An issued code: the command's stored outcome and, for a success, the code
/// itself, derived again from the server key (it is never stored).
#[derive(Debug)]
pub struct Issued {
    pub completed: Completed,
    pub code: Option<EnrollmentCode>,
    /// The till's branch's connect reference when the code was issued.
    pub connect_ref: Option<ConnectRef>,
}

/// How many times issuing tries a fresh code before giving up on one that
/// collides with a live code of the same branch (one in 10^6 each).
const ISSUE_TRIES: usize = 8;

/// `issue_device_enrollment_code` (04 §8.0.4): permission `device.manage`,
/// sensitive (R-05). The till must be the session organization's and active
/// (`till_not_found`, stored). The code is bound to the till's branch and
/// lasts 10 minutes. While the branch is paused after five wrong codes,
/// `enrollment_locked` (stored). The branch's expired codes are cancelled
/// first, so a 6-digit code can come round again.
pub async fn issue_device_enrollment_code(
    pool: &PgPool,
    signed_in: &SignedIn,
    key: IdempotencyKey,
    correlation_id: &str,
    till_id: Uuid,
    auth_key: &AuthKey,
) -> Result<Issued, CommandError> {
    let command = Command::new(
        "issue_device_enrollment_code",
        key,
        Fingerprint::new(1, till_id.as_bytes()),
        correlation_id,
    )
    .sensitive();
    let issuer = signed_in.user_id();
    let hash_key = auth_key.clone();
    let completed = CommandTx::run_member(
        pool,
        signed_in,
        MANAGE,
        command,
        |tx: &mut CommandTx<Shared>| {
            let hash_key = hash_key.clone();
            Box::pin(async move {
                let found: Option<(Uuid, String)> = tx
                    .fetch_optional(sqlx::query_as(
                        "SELECT b.id, b.connect_ref FROM retail.till_v1 t \
                         JOIN shared.branches b ON b.id = t.branch_ref \
                         WHERE t.id = $1 AND t.status = 'active'",
                    ).bind(till_id))
                    .await?;
                let Some((branch_id, connect_ref)) = found else {
                    return Ok(Decision::Refuse {
                        code: "till_not_found",
                    });
                };
                let paused: i32 = tx
                    .fetch_scalar(
                        sqlx::query_scalar("SELECT shared.branch_enrollment_paused($1)")
                            .bind(branch_id),
                    )
                    .await?;
                if paused > 0 {
                    return Ok(Decision::Refuse {
                        code: "enrollment_locked",
                    });
                }
                tx.execute(
                    sqlx::query(
                        "UPDATE shared.device_enrollment_codes SET cancelled_at = clock_timestamp() \
                         WHERE branch_ref = $1 AND used_at IS NULL AND cancelled_at IS NULL \
                           AND expires_at <= clock_timestamp()",
                    )
                    .bind(branch_id),
                )
                .await?;
                let reference: ConnectRef = connect_ref
                    .parse()
                    .map_err(|_| sqlx::Error::Protocol("a stored connect reference does not parse".into()))?;
                let mut fresh = None;
                for _ in 0..ISSUE_TRIES {
                    let id = new_id();
                    let hash = EnrollmentCode::derive(&hash_key, id).hash(&hash_key, &reference);
                    let taken: bool = tx
                        .fetch_scalar(
                            sqlx::query_scalar(
                                "SELECT EXISTS (SELECT 1 FROM shared.device_enrollment_codes \
                                 WHERE code_hash = $1 AND used_at IS NULL AND cancelled_at IS NULL)",
                            )
                            .bind(hash.as_slice()),
                        )
                        .await?;
                    if !taken {
                        fresh = Some((id, hash));
                        break;
                    }
                }
                let (id, hash) = fresh.ok_or_else(|| {
                    sqlx::Error::Protocol("no free enrollment code for the branch".into())
                })?;
                let expires_at: String = tx
                    .fetch_scalar(
                        sqlx::query_scalar(
                            "INSERT INTO shared.device_enrollment_codes \
                         (id, organization_id, till_ref, branch_ref, code_hash, issued_by_user_id, \
                          created_at, expires_at) \
                         VALUES ($1, $2, $3, $4, $5, $6, clock_timestamp(), \
                                 clock_timestamp() + interval '10 minutes') \
                         RETURNING to_char(expires_at AT TIME ZONE 'UTC', \
                                           'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"')",
                        )
                        .bind(id)
                        .bind(tx.organization_id().as_uuid())
                        .bind(till_id)
                        .bind(branch_id)
                        .bind(hash.as_slice())
                        .bind(issuer),
                    )
                    .await?;
                Ok(Decision::Commit {
                    result: json!({
                        "enrollment_code_id": id,
                        "till_id": till_id,
                        "branch_id": branch_id,
                        "connect_ref": connect_ref,
                        "expires_at": expires_at,
                    }),
                    audit: Audit::new("issue_device_enrollment_code", "device_enrollment_code", id),
                    events: vec![],
                })
            })
        },
    )
    .await?;
    let (code, connect_ref) = match &completed.outcome {
        Outcome::Succeeded(result) => (
            result["enrollment_code_id"]
                .as_str()
                .and_then(|id| id.parse().ok())
                .map(|id| EnrollmentCode::derive(auth_key, id)),
            result["connect_ref"].as_str().and_then(|r| r.parse().ok()),
        ),
        Outcome::Refused(_) => (None, None),
    };
    Ok(Issued {
        completed,
        code,
        connect_ref,
    })
}

/// A terminal's try, and whether wrong tries across Scanpay are unusually
/// many (300 in 15 minutes, Proposed): a signal for the security log, never
/// a block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attempt<T> {
    pub outcome: T,
    pub alarm: bool,
}

/// What `check_enrollment_code` found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CodeCheck {
    /// A live code: the place it connects to, to confirm before enrolling.
    Valid {
        organization_name: String,
        branch_name: String,
    },
    /// `rate_limited`, `code_invalid` (also an unknown connect reference),
    /// `code_used` or `code_expired`.
    Refused(&'static str),
}

fn refusal_code(outcome: &str) -> Result<&'static str, sqlx::Error> {
    Ok(match outcome {
        "rate_limited" => "rate_limited",
        "code_invalid" => "code_invalid",
        "code_used" => "code_used",
        "code_expired" => "code_expired",
        "device_already_bound" => "device_already_bound",
        _ => return Err(sqlx::Error::Protocol("unknown enrollment outcome".into())),
    })
}

/// `check_enrollment_code` (slice 2b): with no session, whether a connect
/// reference and code name a live code, and the business and branch names.
/// Never uses the code; a wrong one counts against the address and the
/// branch, in one committed transaction, as an enrollment's does.
pub async fn check_enrollment_code(
    pool: &PgPool,
    auth_key: &AuthKey,
    address: IpAddr,
    connect_ref: &ConnectRef,
    code: &EnrollmentCode,
) -> Result<Attempt<CodeCheck>, sqlx::Error> {
    let mut tx = AuthTx::begin(pool).await?;
    let row: Option<(String, Option<String>, Option<String>, bool)> = tx
        .fetch_optional(
            sqlx::query_as(
                "SELECT outcome, organization_name, branch_name, alarm \
                 FROM shared.check_enrollment_code($1, $2, $3)",
            )
            .bind(address_hash(auth_key, address).as_slice())
            .bind(connect_ref.as_str())
            .bind(code.hash(auth_key, connect_ref).as_slice()),
        )
        .await?;
    tx.commit().await?;
    let (outcome, organization_name, branch_name, alarm) = row.ok_or(sqlx::Error::RowNotFound)?;
    let outcome = match (outcome.as_str(), organization_name, branch_name) {
        ("valid", Some(organization_name), Some(branch_name)) => CodeCheck::Valid {
            organization_name,
            branch_name,
        },
        (other, ..) => CodeCheck::Refused(refusal_code(other)?),
    };
    Ok(Attempt { outcome, alarm })
}

/// What a terminal sends to enroll.
pub struct NewDevice<'a> {
    pub connect_ref: &'a ConnectRef,
    pub code: &'a EnrollmentCode,
    pub device: &'a DeviceKey,
    pub name: &'a DeviceName,
    pub kind: TerminalKind,
}

/// What `enroll_device` found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Enrollment {
    /// The device is active; `replayed` when this key had already enrolled
    /// with this code (a retry).
    Enrolled {
        device_id: Uuid,
        organization_id: OrganizationId,
        till_id: Uuid,
        replayed: bool,
    },
    /// `rate_limited`, `code_invalid`, `code_used`, `code_expired` or
    /// `device_already_bound`.
    Refused(&'static str),
}

/// What `shared.enroll_device` answers: outcome, device, organization, till,
/// alarm.
type EnrollRow = (String, Option<Uuid>, Option<Uuid>, Option<Uuid>, bool);

/// `enroll_device` (04 §8.0.3; slice 2b): the holder of a connect reference
/// and a code, with no session. The caller has already checked the
/// terminal's proof of its key. Everything, including counting a failure
/// against `address` and the branch, happens in `shared.enroll_device`, in
/// one committed transaction.
pub async fn enroll_device(
    pool: &PgPool,
    auth_key: &AuthKey,
    address: IpAddr,
    new: &NewDevice<'_>,
    correlation_id: &str,
) -> Result<Attempt<Enrollment>, sqlx::Error> {
    let mut tx = AuthTx::begin(pool).await?;
    let row: Option<EnrollRow> = tx
        .fetch_optional(
            sqlx::query_as(
                "SELECT outcome, device_id, organization_id, till_ref, alarm \
                 FROM shared.enroll_device($1, $2, $3, $4, $5, $6, $7, $8)",
            )
            .bind(address_hash(auth_key, address).as_slice())
            .bind(new.connect_ref.as_str())
            .bind(new.code.hash(auth_key, new.connect_ref).as_slice())
            .bind(new_id())
            .bind(new.device.spki_der())
            .bind(new.name.as_str())
            .bind(new.kind.as_str())
            .bind(correlation_id),
        )
        .await?;
    tx.commit().await?;
    let Some((outcome, device_id, organization_id, till_id, alarm)) = row else {
        return Err(sqlx::Error::RowNotFound);
    };
    let enrolled = |replayed| match (
        device_id,
        organization_id.map(OrganizationId::try_from),
        till_id,
    ) {
        (Some(device_id), Some(Ok(organization_id)), Some(till_id)) => Ok(Enrollment::Enrolled {
            device_id,
            organization_id,
            till_id,
            replayed,
        }),
        _ => Err(sqlx::Error::Protocol(
            "an enrollment without its device".into(),
        )),
    };
    let outcome = match outcome.as_str() {
        "enrolled" => enrolled(false)?,
        "replayed" => enrolled(true)?,
        other => Enrollment::Refused(refusal_code(other)?),
    };
    Ok(Attempt { outcome, alarm })
}

/// `revoke_device` (04 §8.0.4): permission `device.manage`, sensitive.
/// `device_not_found` (also for another organization's device) and
/// `already_revoked` are stored. Revocation is immediate and final, and ends
/// the device's cashier session.
pub async fn revoke_device(
    pool: &PgPool,
    signed_in: &SignedIn,
    key: IdempotencyKey,
    correlation_id: &str,
    device_id: Uuid,
) -> Result<Completed, CommandError> {
    let command = Command::new(
        "revoke_device",
        key,
        Fingerprint::new(1, device_id.as_bytes()),
        correlation_id,
    )
    .sensitive()
    .target("device", device_id);
    let revoker = signed_in.user_id();
    CommandTx::run_member(
        pool,
        signed_in,
        MANAGE,
        command,
        |tx: &mut CommandTx<Shared>| {
            Box::pin(async move {
                let status: String = tx
                    .fetch_scalar(
                        sqlx::query_scalar(
                            "SELECT coalesce( \
                           (SELECT status FROM shared.devices WHERE id = $1 FOR UPDATE), 'none')",
                        )
                        .bind(device_id),
                    )
                    .await?;
                match status.as_str() {
                    "none" => {
                        return Ok(Decision::Refuse {
                            code: "device_not_found",
                        });
                    }
                    "revoked" => {
                        return Ok(Decision::Refuse {
                            code: "already_revoked",
                        });
                    }
                    _ => {}
                }
                tx.execute(
                sqlx::query(
                    "UPDATE shared.devices SET status = 'revoked', revoked_at = clock_timestamp(), \
                     revoked_by_user_id = $2, version = version + 1 WHERE id = $1",
                )
                .bind(device_id)
                .bind(revoker),
            )
            .await?;
                // Revocation ends every cashier session on the device (04 §8.0.3).
                tx.execute(
                    sqlx::query(
                        "UPDATE shared.cashier_sessions SET state = 'revoked', \
                         ended_reason = 'device_revoked', ended_at = clock_timestamp(), \
                         version = version + 1 WHERE device_id = $1 AND state = 'active'",
                    )
                    .bind(device_id),
                )
                .await?;
                Ok(Decision::Commit {
                    result: json!({ "device_id": device_id, "status": "revoked" }),
                    audit: Audit::new("revoke_device", "device", device_id),
                    events: vec![],
                })
            })
        },
    )
    .await
}

/// One device, as the API lists it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, sqlx::FromRow)]
pub struct Device {
    pub device_id: Uuid,
    pub till_id: Uuid,
    /// Set at enrollment; none for a device enrolled before slice 2b.
    pub name: Option<String>,
    /// `countertop`, `handheld` or `phone`; none before slice 2b.
    pub kind: Option<String>,
    pub status: String,
    pub enrolled_at: String,
    pub revoked_at: Option<String>,
}

/// The session organization's devices, newest first (permission
/// `device.manage`). Bounded at 500 rows and unpaged (Proposed, 05 §2).
pub async fn list_devices(
    pool: &PgPool,
    signed_in: &SignedIn,
) -> Result<Vec<Device>, CommandError> {
    let mut tx = ReadTx::<Shared>::begin_member(pool, signed_in, Some(MANAGE)).await?;
    let devices = tx
        .fetch_all(sqlx::query_as(
            "SELECT id AS device_id, till_ref AS till_id, name, terminal_kind AS kind, status, \
                    to_char(enrolled_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"') \
                        AS enrolled_at, \
                    to_char(revoked_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"') \
                        AS revoked_at \
             FROM shared.devices ORDER BY enrolled_at DESC, id LIMIT 500",
        ))
        .await?;
    tx.finish().await?;
    Ok(devices)
}
