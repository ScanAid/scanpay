//! Founding claims (decided by Mwapsam 27 Dec 2026: ScanPay registers
//! businesses): the owner whose phone a staff member registered lists their
//! pending claims and accepts one, which makes them the founding Owner when
//! organization consumes `founding_claim.accepted`.

use scanpay_tx::{
    Audit, Command, CommandError, CommandTx, Completed, Decision, Event, Fingerprint, ReadTx,
    SignedIn, domain::Shared,
};
use scanpay_types::{IdempotencyKey, OrganizationId, PhoneE164, new_id};
use serde::Serialize;
use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;

use super::{HOLDS_GRANT, REGISTER_BUSINESS};
use crate::domain::{
    branch::{BranchAddress, ContactChange},
    registration::{CLAIM_VALID_DAYS, Correction, EndReason},
};

/// A pending founding claim as its owner sees it: the details ScanPay
/// registered, for them to check before accepting.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, sqlx::FromRow)]
pub struct FoundingClaim {
    pub founding_claim_id: Uuid,
    pub organization_id: Uuid,
    pub legal_name: String,
    pub trading_name: Option<String>,
    pub tpin: String,
    pub product: String,
    pub expires_at: String,
    /// The first branch's contact details, if staff recorded them (slice 2d).
    pub branch_phone: Option<String>,
    pub branch_address: Option<String>,
}

/// The signed-in user's pending, unexpired claims, addressed to their own
/// verified phone, oldest first. No organization needs to be selected.
pub async fn my_founding_claims(
    pool: &PgPool,
    signed_in: &SignedIn,
) -> Result<Vec<FoundingClaim>, sqlx::Error> {
    let mut read = ReadTx::<Shared>::begin_user(pool, signed_in).await?;
    let claims = read
        .fetch_all(
            sqlx::query_as(
                "SELECT id AS founding_claim_id, organization_id, legal_name, trading_name, tpin, \
                    product, branch_phone, branch_address, \
                    to_char(expires_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"') \
                        AS expires_at \
             FROM shared.founding_claims \
             WHERE status = 'pending' AND expires_at > clock_timestamp() \
               AND phone_e164 IN (SELECT value_e164 FROM shared.user_identifiers \
                                  WHERE user_id = $1 AND verified_at IS NOT NULL) \
             ORDER BY created_at, id LIMIT 100",
            )
            .bind(signed_in.user_id()),
        )
        .await?;
    read.finish().await?;
    Ok(claims)
}

/// An organization the signed-in person belongs to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, sqlx::FromRow)]
pub struct MyOrganization {
    pub organization_id: Uuid,
    pub legal_name: String,
    pub trading_name: Option<String>,
    pub status: String,
    pub product: String,
    pub role_code: String,
    pub membership_status: String,
}

/// The organizations the signed-in user is a live member of (active or
/// suspended), the one joined first first, whatever organization the session
/// has chosen. At most 100.
pub async fn my_organizations(
    pool: &PgPool,
    signed_in: &SignedIn,
) -> Result<Vec<MyOrganization>, sqlx::Error> {
    let mut read = ReadTx::<Shared>::begin_user(pool, signed_in).await?;
    let organizations = read
        .fetch_all(sqlx::query_as(
            "SELECT organization_id, legal_name, trading_name, status, product, role_code, \
                    membership_status \
             FROM shared.member_organizations_v1 ORDER BY joined_at, organization_id LIMIT 100",
        ))
        .await?;
    read.finish().await?;
    Ok(organizations)
}

/// `accept_founding_claim`: the claim's owner accepts it. Unknown, someone
/// else's, cancelled, expired and already accepted claims are all
/// `claim_not_found`, one answer, so nothing about a claim leaks; a retry
/// with the same key replays. `organization_inactive` if the organization
/// was suspended or closed meanwhile. Audited as the owner; the founder's
/// membership is organization's to write (`founding_claim.accepted`).
/// A claim the caller may accept or replay: pending to their own verified
/// phone, or accepted by them.
const CLAIM_FOR_CALLER: &str = "SELECT organization_id FROM shared.founding_claims \
     WHERE id = $1 \
       AND ((status = 'pending' \
             AND phone_e164 IN (SELECT value_e164 FROM shared.user_identifiers \
                                WHERE user_id = $2 AND verified_at IS NOT NULL)) \
            OR (status = 'accepted' AND ended_by_user_id = $2))";

pub async fn accept_founding_claim(
    pool: &PgPool,
    signed_in: &SignedIn,
    key: IdempotencyKey,
    correlation_id: &str,
    claim_id: Uuid,
) -> Result<Completed, CommandError> {
    // The organization comes only from a claim addressed to this user's own
    // verified phone, or accepted by them, never the request. Filtered here
    // as well as by policy: staff read every claim (`staff_read`), and their
    // own list and pre-read must not include other people's.
    let mut read = ReadTx::<Shared>::begin_user(pool, signed_in).await?;
    let found: Option<(Uuid,)> = read
        .fetch_optional(
            sqlx::query_as(CLAIM_FOR_CALLER)
                .bind(claim_id)
                .bind(signed_in.user_id()),
        )
        .await?;
    read.finish().await?;
    let Some(Ok(organization_id)) = found.map(|(org,)| OrganizationId::try_from(org)) else {
        return Err(CommandError::Refused("claim_not_found"));
    };
    let command = Command::new(
        "accept_founding_claim",
        key,
        Fingerprint::new(1, claim_id.as_bytes()),
        correlation_id,
    );
    let user = signed_in.user_id();
    CommandTx::run_for_invitee(
        pool,
        signed_in,
        organization_id,
        command,
        move |tx: &mut CommandTx<Shared>| {
            Box::pin(async move {
                let org = tx.organization_id().as_uuid();
                let claim: Option<(String, i32)> = tx
                    .fetch_optional(
                        sqlx::query_as(
                            "SELECT product, version FROM shared.founding_claims \
                             WHERE id = $1 AND organization_id = $2 AND status = 'pending' \
                               AND expires_at > clock_timestamp() \
                               AND phone_e164 IN \
                                   (SELECT value_e164 FROM shared.user_identifiers \
                                    WHERE user_id = $3 AND verified_at IS NOT NULL) \
                             FOR UPDATE",
                        )
                        .bind(claim_id)
                        .bind(org)
                        .bind(user),
                    )
                    .await?;
                let Some((product, version)) = claim else {
                    return Ok(Decision::Refuse {
                        code: "claim_not_found",
                    });
                };
                let status: Option<(String,)> = tx
                    .fetch_optional(
                        sqlx::query_as("SELECT status FROM shared.organizations WHERE id = $1")
                            .bind(org),
                    )
                    .await?;
                if status.as_ref().map(|(s,)| s.as_str()) != Some("active") {
                    return Ok(Decision::Refuse {
                        code: "organization_inactive",
                    });
                }
                tx.execute(
                    sqlx::query(
                        "UPDATE shared.founding_claims SET status = 'accepted', \
                         ended_at = clock_timestamp(), ended_by_user_id = $2, \
                         version = version + 1 WHERE id = $1",
                    )
                    .bind(claim_id)
                    .bind(user),
                )
                .await?;
                Ok(Decision::Commit {
                    result: json!({ "organization_id": org, "founding_claim_id": claim_id }),
                    audit: Audit::new("accept_founding_claim", "founding_claim", claim_id),
                    events: vec![Event::new(
                        "founding_claim.accepted",
                        1,
                        "founding_claim",
                        claim_id,
                        i64::from(version) + 1,
                        json!({
                            "organization_id": org,
                            "founding_claim_id": claim_id,
                            "founding_user_id": user,
                            "product": product,
                        }),
                    )],
                })
            })
        },
    )
    .await
}

/// Changes the default branch's contact details where `change` names them
/// (slice 2d), before a claim copies them.
pub(crate) async fn set_first_branch(
    tx: &mut CommandTx<Shared>,
    change: &ContactChange,
) -> Result<(), sqlx::Error> {
    if change.is_empty() {
        return Ok(());
    }
    let organization = tx.organization_id().as_uuid();
    tx.execute(
        sqlx::query(
            "UPDATE shared.branches SET phone = CASE WHEN $2 THEN $3 ELSE phone END, \
                 address = CASE WHEN $4 THEN $5 ELSE address END, version = version + 1 \
             WHERE organization_id = $1 AND is_default",
        )
        .bind(organization)
        .bind(change.phone.is_some())
        .bind(change.phone.iter().flatten().next().map(PhoneE164::as_str))
        .bind(change.address.is_some())
        .bind(
            change
                .address
                .iter()
                .flatten()
                .next()
                .map(BranchAddress::as_str),
        ),
    )
    .await?;
    Ok(())
}

/// A founding claim to write: the owner's phone and the registered details.
pub(crate) struct NewClaim<'a> {
    pub phone: &'a str,
    pub legal_name: &'a str,
    pub trading_name: Option<&'a str>,
    pub tpin: &'a str,
    pub product: &'a str,
    pub staff: Uuid,
}

/// Writes a pending claim in the handle's organization, valid
/// `CLAIM_VALID_DAYS` from now, with a copy of the default branch's contact
/// details for the owner to check: its id and expiry (RFC 3339, UTC).
pub(crate) async fn insert_claim(
    tx: &mut CommandTx<Shared>,
    claim: NewClaim<'_>,
) -> Result<(Uuid, String), sqlx::Error> {
    let id = new_id();
    let organization = tx.organization_id().as_uuid();
    let expires_at: String = tx
        .fetch_scalar(
            sqlx::query_scalar(
                "WITH t AS (SELECT clock_timestamp() AS at) \
                 INSERT INTO shared.founding_claims \
                 (id, organization_id, phone_e164, legal_name, trading_name, tpin, product, \
                  status, created_by_user_id, created_at, expires_at, version, \
                  branch_phone, branch_address) \
                 SELECT $1, $2, $3, $4, $5, $6, $7, 'pending', $8, at, \
                        at + make_interval(days => $9), 1, b.phone, b.address \
                 FROM t JOIN shared.branches b ON b.organization_id = $2 AND b.is_default \
                 RETURNING to_char(expires_at AT TIME ZONE 'UTC', \
                                   'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"')",
            )
            .bind(id)
            .bind(organization)
            .bind(claim.phone)
            .bind(claim.legal_name)
            .bind(claim.trading_name)
            .bind(claim.tpin)
            .bind(claim.product)
            .bind(claim.staff)
            .bind(CLAIM_VALID_DAYS),
        )
        .await?;
    Ok((id, expires_at))
}

/// The organization a staff command acts on, found through the staff read
/// (`sql` selects an `organization_id` by `$1`), or the refusal that keeps
/// nothing: `not_permitted` without `register_business`, else `not_found`.
async fn staff_target(
    pool: &PgPool,
    signed_in: &SignedIn,
    sql: &'static str,
    id: Uuid,
    not_found: &'static str,
) -> Result<OrganizationId, CommandError> {
    let mut read = ReadTx::<Shared>::begin_user(pool, signed_in).await?;
    let staff: bool = read
        .fetch_scalar(sqlx::query_scalar(HOLDS_GRANT).bind(REGISTER_BUSINESS))
        .await?;
    if !staff {
        read.finish().await?;
        return Err(CommandError::Refused("not_permitted"));
    }
    let found: Option<(Uuid,)> = read.fetch_optional(sqlx::query_as(sql).bind(id)).await?;
    read.finish().await?;
    found
        .and_then(|(org,)| OrganizationId::try_from(org).ok())
        .ok_or(CommandError::Refused(not_found))
}

/// Inside a staff command: locks the organization, then rechecks the grant.
/// `Some(refusal)` if the caller may not act or the organization is gone;
/// otherwise its status.
async fn lock_for_staff(
    tx: &mut CommandTx<Shared>,
) -> Result<Result<String, &'static str>, sqlx::Error> {
    let org = tx.organization_id().as_uuid();
    let status: Option<(String,)> = tx
        .fetch_optional(
            sqlx::query_as("SELECT status FROM shared.organizations WHERE id = $1 FOR UPDATE")
                .bind(org),
        )
        .await?;
    let Some((status,)) = status else {
        return Ok(Err("organization_not_found"));
    };
    let staff: bool = tx
        .fetch_scalar(sqlx::query_scalar(HOLDS_GRANT).bind(REGISTER_BUSINESS))
        .await?;
    if !staff {
        return Ok(Err("not_permitted"));
    }
    Ok(Ok(status))
}

/// Whether the registration is final: a claim was accepted, or the
/// organization was founded before ScanPay registered businesses (no claim).
async fn founded(tx: &mut CommandTx<Shared>) -> Result<bool, sqlx::Error> {
    let org = tx.organization_id().as_uuid();
    tx.fetch_scalar(
        sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM shared.founding_claims \
                            WHERE organization_id = $1 AND status = 'accepted') \
                 OR NOT EXISTS (SELECT 1 FROM shared.founding_claims WHERE organization_id = $1)",
        )
        .bind(org),
    )
    .await
}

/// The organization's pending claim, locked: its id, phone and whether it
/// has expired.
async fn pending_claim(
    tx: &mut CommandTx<Shared>,
) -> Result<Option<(Uuid, String, bool)>, sqlx::Error> {
    let org = tx.organization_id().as_uuid();
    tx.fetch_optional(
        sqlx::query_as(
            "SELECT id, phone_e164, expires_at <= clock_timestamp() FROM shared.founding_claims \
             WHERE organization_id = $1 AND status = 'pending' FOR UPDATE",
        )
        .bind(org),
    )
    .await
}

async fn end_claim(
    tx: &mut CommandTx<Shared>,
    claim: Uuid,
    status: &'static str,
    staff: Option<Uuid>,
    reason: Option<&str>,
) -> Result<(), sqlx::Error> {
    tx.execute(
        sqlx::query(
            "UPDATE shared.founding_claims SET status = $2, ended_at = clock_timestamp(), \
             ended_by_user_id = $3, end_reason = $4, version = version + 1 WHERE id = $1",
        )
        .bind(claim)
        .bind(status)
        .bind(staff)
        .bind(reason),
    )
    .await?;
    Ok(())
}

/// `cancel_founding_claim` (slice R2; decided by Mwapsam 27 Dec 2026): staff
/// holding `register_business` end a pending claim with a reason, kept on
/// the claim, so its owner can no longer accept it (`claim_not_found` for
/// them, as for an unknown claim). `claim_not_pending` once it has ended;
/// `claim_not_found` for staff if there is no such claim. Audited as the
/// staff member.
pub async fn cancel_founding_claim(
    pool: &PgPool,
    signed_in: &SignedIn,
    key: IdempotencyKey,
    correlation_id: &str,
    claim_id: Uuid,
    reason: &EndReason,
) -> Result<Completed, CommandError> {
    let organization_id = staff_target(
        pool,
        signed_in,
        "SELECT organization_id FROM shared.founding_claims WHERE id = $1",
        claim_id,
        "claim_not_found",
    )
    .await?;
    let mut fingerprint = claim_id.as_bytes().to_vec();
    fingerprint.extend_from_slice(reason.as_str().as_bytes());
    let command = Command::new(
        "cancel_founding_claim",
        key,
        Fingerprint::new(1, &fingerprint),
        correlation_id,
    );
    let staff = signed_in.user_id();
    let reason = reason.clone();
    CommandTx::run_for_invitee(
        pool,
        signed_in,
        organization_id,
        command,
        move |tx: &mut CommandTx<Shared>| {
            let reason = reason.clone();
            Box::pin(async move {
                if let Err(code) = lock_for_staff(tx).await? {
                    return Ok(Decision::Refuse { code });
                }
                let org = tx.organization_id().as_uuid();
                let status: Option<(String,)> = tx
                    .fetch_optional(
                        sqlx::query_as(
                            "SELECT status FROM shared.founding_claims \
                             WHERE id = $1 AND organization_id = $2 FOR UPDATE",
                        )
                        .bind(claim_id)
                        .bind(org),
                    )
                    .await?;
                match status.as_ref().map(|(s,)| s.as_str()) {
                    None => {
                        return Ok(Decision::Refuse {
                            code: "claim_not_found",
                        });
                    }
                    Some("pending") => {}
                    Some(_) => {
                        return Ok(Decision::Refuse {
                            code: "claim_not_pending",
                        });
                    }
                }
                end_claim(
                    tx,
                    claim_id,
                    "cancelled",
                    Some(staff),
                    Some(reason.as_str()),
                )
                .await?;
                Ok(Decision::Commit {
                    result: json!({
                        "founding_claim_id": claim_id,
                        "organization_id": org,
                        "status": "cancelled",
                    }),
                    audit: Audit::new("cancel_founding_claim", "founding_claim", claim_id),
                    events: vec![],
                })
            })
        },
    )
    .await
}

const ORGANIZATION_BY_ID: &str = "SELECT id FROM shared.organizations WHERE id = $1";

/// `issue_founding_claim` (slice R2): staff holding `register_business`
/// issue a new claim for an organization not yet founded, to `owner_phone`,
/// with its registered details and the product of its latest claim, valid
/// 30 days. A pending claim that has expired ends `expired` first; one that
/// hasn't is `claim_pending` (cancel it first). `already_founded` once a
/// claim was accepted (or for an organization founded before registration
/// existed), `organization_inactive`, `organization_not_found`.
pub async fn issue_founding_claim(
    pool: &PgPool,
    signed_in: &SignedIn,
    key: IdempotencyKey,
    correlation_id: &str,
    organization: Uuid,
    owner_phone: &PhoneE164,
) -> Result<Completed, CommandError> {
    let organization_id = staff_target(
        pool,
        signed_in,
        ORGANIZATION_BY_ID,
        organization,
        "organization_not_found",
    )
    .await?;
    let command = Command::new(
        "issue_founding_claim",
        key,
        Fingerprint::new(1, owner_phone.as_str().as_bytes()),
        correlation_id,
    );
    let staff = signed_in.user_id();
    let phone = owner_phone.as_str().to_owned();
    CommandTx::run_for_invitee(
        pool,
        signed_in,
        organization_id,
        command,
        move |tx: &mut CommandTx<Shared>| {
            let phone = phone.clone();
            Box::pin(async move {
                let status = match lock_for_staff(tx).await? {
                    Ok(status) => status,
                    Err(code) => return Ok(Decision::Refuse { code }),
                };
                if founded(tx).await? {
                    return Ok(Decision::Refuse {
                        code: "already_founded",
                    });
                }
                if status != "active" {
                    return Ok(Decision::Refuse {
                        code: "organization_inactive",
                    });
                }
                if let Some((pending, _, expired)) = pending_claim(tx).await? {
                    if !expired {
                        return Ok(Decision::Refuse {
                            code: "claim_pending",
                        });
                    }
                    end_claim(tx, pending, "expired", None, None).await?;
                }
                let org = tx.organization_id().as_uuid();
                // Registered through a claim, so it has a TPIN and a product.
                let details: Option<(String, Option<String>, String, String)> = tx
                    .fetch_optional(
                        sqlx::query_as(
                            "SELECT o.legal_name, o.trading_name, o.tpin, c.product \
                             FROM shared.organizations o \
                             JOIN LATERAL (SELECT product FROM shared.founding_claims \
                                           WHERE organization_id = o.id \
                                           ORDER BY created_at DESC, id DESC LIMIT 1) c ON true \
                             WHERE o.id = $1",
                        )
                        .bind(org),
                    )
                    .await?;
                let Some((legal_name, trading_name, tpin, product)) = details else {
                    return Ok(Decision::Refuse {
                        code: "already_founded",
                    });
                };
                let (claim, expires_at) = insert_claim(
                    tx,
                    NewClaim {
                        phone: &phone,
                        legal_name: &legal_name,
                        trading_name: trading_name.as_deref(),
                        tpin: &tpin,
                        product: &product,
                        staff,
                    },
                )
                .await?;
                Ok(Decision::Commit {
                    result: json!({
                        "organization_id": org,
                        "founding_claim_id": claim,
                        "claim_expires_at": expires_at,
                    }),
                    audit: Audit::new("issue_founding_claim", "founding_claim", claim),
                    events: vec![],
                })
            })
        },
    )
    .await
}

/// The claim a correction replaces is ended with this reason.
const CORRECTED: &str = "details corrected";

/// `correct_registration` (slice R2): staff holding `register_business`
/// replace a registration's names, product and TPIN, and the first branch's
/// phone and address where named (slice 2d), while its claim is
/// pending. The organization is updated, and the pending claim is ended
/// (`cancelled`, "details corrected") and reissued to the same phone with
/// the corrected details, valid 30 days from now. `claim_not_pending` when
/// no unexpired claim is open (the product lives on the claim until the
/// owner accepts; issue one first); `already_founded`,
/// `organization_inactive`, `organization_not_found`.
pub async fn correct_registration(
    pool: &PgPool,
    signed_in: &SignedIn,
    key: IdempotencyKey,
    correlation_id: &str,
    organization: Uuid,
    correction: &Correction,
) -> Result<Completed, CommandError> {
    let organization_id = staff_target(
        pool,
        signed_in,
        ORGANIZATION_BY_ID,
        organization,
        "organization_not_found",
    )
    .await?;
    let command = Command::new(
        "correct_registration",
        key,
        Fingerprint::new(1, &correction.canonical()),
        correlation_id,
    );
    let staff = signed_in.user_id();
    CommandTx::run_for_invitee(
        pool,
        signed_in,
        organization_id,
        command,
        |tx: &mut CommandTx<Shared>| {
            let correction = correction.clone();
            Box::pin(async move {
                let status = match lock_for_staff(tx).await? {
                    Ok(status) => status,
                    Err(code) => return Ok(Decision::Refuse { code }),
                };
                if founded(tx).await? {
                    return Ok(Decision::Refuse {
                        code: "already_founded",
                    });
                }
                if status != "active" {
                    return Ok(Decision::Refuse {
                        code: "organization_inactive",
                    });
                }
                let Some((pending, phone, false)) = pending_claim(tx).await? else {
                    return Ok(Decision::Refuse {
                        code: "claim_not_pending",
                    });
                };
                let org = tx.organization_id().as_uuid();
                let organization = correction.organization();
                tx.execute(
                    sqlx::query(
                        "UPDATE shared.organizations SET legal_name = $2, trading_name = $3, \
                         tpin = $4, version = version + 1 WHERE id = $1",
                    )
                    .bind(org)
                    .bind(organization.legal_name())
                    .bind(organization.trading_name())
                    .bind(correction.tpin().as_str()),
                )
                .await?;
                set_first_branch(tx, correction.first_branch()).await?;
                end_claim(tx, pending, "cancelled", Some(staff), Some(CORRECTED)).await?;
                let (claim, expires_at) = insert_claim(
                    tx,
                    NewClaim {
                        phone: &phone,
                        legal_name: organization.legal_name(),
                        trading_name: organization.trading_name(),
                        tpin: correction.tpin().as_str(),
                        product: organization.product().as_str(),
                        staff,
                    },
                )
                .await?;
                Ok(Decision::Commit {
                    result: json!({
                        "organization_id": org,
                        "founding_claim_id": claim,
                        "claim_expires_at": expires_at,
                    }),
                    audit: Audit::new("correct_registration", "organization", org),
                    events: vec![],
                })
            })
        },
    )
    .await
}

/// Where a founding claim stands, as staff see it: a pending claim past its
/// expiry is `expired` here, before the worker ends it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, sqlx::FromRow)]
pub struct ClaimRecord {
    pub founding_claim_id: Uuid,
    pub status: String,
    pub owner_phone: String,
    pub expires_at: String,
    pub ended_at: Option<String>,
    pub end_reason: Option<String>,
}

/// A business as staff holding `register_business` see it (USR-01, slice R3):
/// its registration and its latest founding claim, which carries the product
/// ScanPay registered. A business registered before founding claims existed
/// has none.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RegisteredBusiness {
    pub organization_id: Uuid,
    pub legal_name: String,
    pub trading_name: Option<String>,
    pub tpin: Option<String>,
    pub status: String,
    pub product: Option<String>,
    pub created_at: String,
    pub founding_claim: Option<ClaimRecord>,
}

/// One page of businesses, newest first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RegisteredBusinessPage {
    pub organizations: Vec<RegisteredBusiness>,
    pub next_cursor: Option<Uuid>,
}

/// One business with every founding claim it has had, newest first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RegisteredBusinessDetail {
    #[serde(flatten)]
    pub business: RegisteredBusiness,
    pub founding_claims: Vec<ClaimRecord>,
}

/// What staff search: part of the legal or trading name, any case, or the
/// start of the TPIN. At most this many characters.
pub const SEARCH_MAX: usize = 100;

#[derive(sqlx::FromRow)]
struct BusinessRow {
    organization_id: Uuid,
    legal_name: String,
    trading_name: Option<String>,
    tpin: Option<String>,
    status: String,
    created_at: String,
    product: Option<String>,
    founding_claim_id: Option<Uuid>,
    claim_status: Option<String>,
    owner_phone: Option<String>,
    expires_at: Option<String>,
    ended_at: Option<String>,
    end_reason: Option<String>,
}

impl From<BusinessRow> for RegisteredBusiness {
    fn from(row: BusinessRow) -> Self {
        let founding_claim = match (
            row.founding_claim_id,
            row.claim_status,
            row.owner_phone,
            row.expires_at,
        ) {
            (Some(founding_claim_id), Some(status), Some(owner_phone), Some(expires_at)) => {
                Some(ClaimRecord {
                    founding_claim_id,
                    status,
                    owner_phone,
                    expires_at,
                    ended_at: row.ended_at,
                    end_reason: row.end_reason,
                })
            }
            _ => None,
        };
        Self {
            organization_id: row.organization_id,
            legal_name: row.legal_name,
            trading_name: row.trading_name,
            tpin: row.tpin,
            status: row.status,
            product: row.product,
            created_at: row.created_at,
            founding_claim,
        }
    }
}

macro_rules! utc {
    ($column:literal) => {
        concat!(
            "to_char(",
            $column,
            " AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"')"
        )
    };
}

macro_rules! claim_columns {
    ($t:literal) => {
        concat!(
            $t,
            ".id AS founding_claim_id, ",
            "CASE WHEN ",
            $t,
            ".status = 'pending' AND ",
            $t,
            ".expires_at <= clock_timestamp() ",
            "THEN 'expired' ELSE ",
            $t,
            ".status END AS ",
        )
    };
}

/// The organization's columns and its latest claim's, for `WHERE` and
/// `ORDER BY` to follow. Staff read every organization and claim with no
/// organization context (policy `staff_read`).
macro_rules! select_businesses {
    ($rest:literal) => {
        concat!(
            "SELECT o.id AS organization_id, o.legal_name, o.trading_name, o.tpin, o.status, ",
            utc!("o.created_at"), " AS created_at, c.product, ",
            claim_columns!("c"), "claim_status, c.phone_e164 AS owner_phone, ",
            utc!("c.expires_at"), " AS expires_at, ", utc!("c.ended_at"), " AS ended_at, ",
            "c.end_reason ",
            "FROM shared.organizations o ",
            "LEFT JOIN LATERAL (SELECT * FROM shared.founding_claims f ",
            "WHERE f.organization_id = o.id ORDER BY f.created_at DESC, f.id DESC LIMIT 1) c ON true",
            $rest
        )
    };
}

/// Opens a read for the staff member alone and checks the grant in it.
async fn staff_read(pool: &PgPool, signed_in: &SignedIn) -> Result<ReadTx<Shared>, CommandError> {
    let mut read = ReadTx::<Shared>::begin_user(pool, signed_in).await?;
    let staff: bool = read
        .fetch_scalar(sqlx::query_scalar(HOLDS_GRANT).bind(REGISTER_BUSINESS))
        .await?;
    if !staff {
        read.finish().await?;
        return Err(CommandError::Refused("not_permitted"));
    }
    Ok(read)
}

/// `GET /v1/organizations`: businesses, newest first, after `cursor`,
/// matching `search` if given. Only staff holding `register_business`, else
/// `not_permitted`.
pub async fn registered_businesses(
    pool: &PgPool,
    signed_in: &SignedIn,
    cursor: Option<Uuid>,
    limit: u16,
    search: Option<&str>,
) -> Result<RegisteredBusinessPage, CommandError> {
    let mut read = staff_read(pool, signed_in).await?;
    // strpos and starts_with, not LIKE, so a % or _ in a search is a character.
    let rows: Vec<BusinessRow> = read
        .fetch_all(
            sqlx::query_as(select_businesses!(
                " WHERE ($1::uuid IS NULL OR o.id < $1) \
                   AND ($2::text IS NULL OR strpos(lower(o.legal_name), lower($2)) > 0 \
                        OR strpos(lower(coalesce(o.trading_name, '')), lower($2)) > 0 \
                        OR starts_with(coalesce(o.tpin, ''), $2)) \
                 ORDER BY o.id DESC LIMIT $3"
            ))
            .bind(cursor)
            .bind(search)
            .bind(i64::from(limit) + 1),
        )
        .await?;
    read.finish().await?;
    let more = rows.len() > usize::from(limit);
    let organizations: Vec<RegisteredBusiness> = rows
        .into_iter()
        .take(usize::from(limit))
        .map(RegisteredBusiness::from)
        .collect();
    let next_cursor = more
        .then(|| organizations.last().map(|o| o.organization_id))
        .flatten();
    Ok(RegisteredBusinessPage {
        organizations,
        next_cursor,
    })
}

/// `GET /v1/organizations/{id}`: one business and its claims, newest first
/// (at most 50). `organization_not_found` if there is none.
pub async fn registered_business(
    pool: &PgPool,
    signed_in: &SignedIn,
    organization_id: Uuid,
) -> Result<RegisteredBusinessDetail, CommandError> {
    let mut read = staff_read(pool, signed_in).await?;
    let row: Option<BusinessRow> = read
        .fetch_optional(
            sqlx::query_as(select_businesses!(" WHERE o.id = $1")).bind(organization_id),
        )
        .await?;
    let Some(row) = row else {
        read.finish().await?;
        return Err(CommandError::Refused("organization_not_found"));
    };
    let founding_claims: Vec<ClaimRecord> = read
        .fetch_all(
            sqlx::query_as(concat!(
                "SELECT ",
                claim_columns!("f"),
                "status, f.phone_e164 AS owner_phone, ",
                utc!("f.expires_at"),
                " AS expires_at, ",
                utc!("f.ended_at"),
                " AS ended_at, ",
                "f.end_reason FROM shared.founding_claims f WHERE f.organization_id = $1 ",
                "ORDER BY f.created_at DESC, f.id DESC LIMIT 50"
            ))
            .bind(organization_id),
        )
        .await?;
    read.finish().await?;
    Ok(RegisteredBusinessDetail {
        business: row.into(),
        founding_claims,
    })
}
