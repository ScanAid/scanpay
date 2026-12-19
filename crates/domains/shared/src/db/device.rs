//! Device enrollment (04 §8.0.2–8.0.4; R-06): issuing a code, enrolling a
//! terminal with it, revoking and listing devices.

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
    device::{EnrollmentCode, address_hash},
};

/// DEC-31: Owner and Manager register and revoke devices and issue codes.
const MANAGE: &str = "device.manage";

/// An issued code: the command's stored outcome and, for a success, the code
/// itself, derived again from the server key (it is never stored).
#[derive(Debug)]
pub struct Issued {
    pub completed: Completed,
    pub code: Option<EnrollmentCode>,
}

/// `issue_device_enrollment_code` (04 §8.0.4): permission `device.manage`,
/// sensitive (R-05). The till must be the session organization's and active
/// (`till_not_found`, stored). The code lasts 10 minutes.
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
                let tills: i64 = tx
                .fetch_scalar(
                    sqlx::query_scalar(
                        "SELECT count(*) FROM retail.till_v1 WHERE id = $1 AND status = 'active'",
                    )
                    .bind(till_id),
                )
                .await?;
                if tills == 0 {
                    return Ok(Decision::Refuse {
                        code: "till_not_found",
                    });
                }
                let id = new_id();
                let code = EnrollmentCode::derive(&hash_key, id);
                let expires_at: String = tx
                    .fetch_scalar(
                        sqlx::query_scalar(
                            "INSERT INTO shared.device_enrollment_codes \
                         (id, organization_id, till_ref, code_hash, issued_by_user_id, created_at, \
                          expires_at) \
                         VALUES ($1, $2, $3, $4, $5, clock_timestamp(), \
                                 clock_timestamp() + interval '10 minutes') \
                         RETURNING to_char(expires_at AT TIME ZONE 'UTC', \
                                           'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"')",
                        )
                        .bind(id)
                        .bind(tx.organization_id().as_uuid())
                        .bind(till_id)
                        .bind(code.hash(&hash_key).as_slice())
                        .bind(issuer),
                    )
                    .await?;
                Ok(Decision::Commit {
                    result: json!({
                        "enrollment_code_id": id,
                        "till_id": till_id,
                        "expires_at": expires_at,
                    }),
                    audit: Audit::new("issue_device_enrollment_code", "device_enrollment_code", id),
                    events: vec![],
                })
            })
        },
    )
    .await?;
    let code = match &completed.outcome {
        Outcome::Succeeded(result) => result["enrollment_code_id"]
            .as_str()
            .and_then(|id| id.parse().ok())
            .map(|id| EnrollmentCode::derive(auth_key, id)),
        Outcome::Refused(_) => None,
    };
    Ok(Issued { completed, code })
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

/// What `shared.enroll_device` answers: outcome, device, organization, till.
type EnrollRow = (String, Option<Uuid>, Option<Uuid>, Option<Uuid>);

/// `enroll_device` (04 §8.0.3): the holder of a code, with no session. The
/// caller has already checked the terminal's proof of its key. Everything,
/// including counting a failure against `address`, happens in
/// `shared.enroll_device`, in one committed transaction.
pub async fn enroll_device(
    pool: &PgPool,
    auth_key: &AuthKey,
    address: IpAddr,
    code: &EnrollmentCode,
    device: &DeviceKey,
    correlation_id: &str,
) -> Result<Enrollment, sqlx::Error> {
    let mut tx = AuthTx::begin(pool).await?;
    let row: Option<EnrollRow> = tx
        .fetch_optional(
            sqlx::query_as(
                "SELECT outcome, device_id, organization_id, till_ref \
                 FROM shared.enroll_device($1, $2, $3, $4, $5)",
            )
            .bind(address_hash(auth_key, address).as_slice())
            .bind(code.hash(auth_key).as_slice())
            .bind(new_id())
            .bind(device.spki_der())
            .bind(correlation_id),
        )
        .await?;
    tx.commit().await?;
    let Some((outcome, device_id, organization_id, till_id)) = row else {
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
    match outcome.as_str() {
        "enrolled" => enrolled(false),
        "replayed" => enrolled(true),
        "rate_limited" => Ok(Enrollment::Refused("rate_limited")),
        "code_invalid" => Ok(Enrollment::Refused("code_invalid")),
        "code_used" => Ok(Enrollment::Refused("code_used")),
        "code_expired" => Ok(Enrollment::Refused("code_expired")),
        "device_already_bound" => Ok(Enrollment::Refused("device_already_bound")),
        _ => Err(sqlx::Error::Protocol("unknown enrollment outcome".into())),
    }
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
            "SELECT id AS device_id, till_ref AS till_id, status, \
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
