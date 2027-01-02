//! ScanPay staff actions on Owners (slice S; decided by Mwapsam 27 Dec 2026).
//! A staff member holding `manage_owners` asks, with an identity check done;
//! another approves. Suspending and removing are then organization's, through
//! `owner_action.approved`; moving a number is done here with the approval
//! (`shared.move_owner_number`). Every command runs in the organization the
//! action is for and is audited there as the staff member.

use scanpay_tx::{
    Audit, Command, CommandError, CommandTx, Completed, Decision, Event, Fingerprint, ReadTx,
    SignedIn, SystemCommand, domain::Shared,
};
use scanpay_types::{IdempotencyKey, OrganizationId, PhoneE164, new_id};
use serde::Serialize;
use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;

use crate::domain::{
    owner_action::{OwnerActionRequest, OwnerChange},
    registration::EndReason,
};

pub(super) const HOLDS: &str = "SELECT shared.holds_staff_scope('manage_owners')";
const OWNERS: &str = "SELECT user_id, display_name, phone_e164 \
                      FROM shared.organization_owners() ORDER BY user_id";
/// The newest actions are listed, at most this many.
const LIST_LIMIT: i64 = 200;

/// An active Owner, with the number on record to call back.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, sqlx::FromRow)]
pub struct OrganizationOwner {
    pub user_id: Uuid,
    pub display_name: Option<String>,
    pub phone_e164: Option<String>,
}

/// An organization's name and active Owners, for staff to check.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OrganizationOwners {
    pub organization_id: Uuid,
    pub legal_name: String,
    pub trading_name: Option<String>,
    pub owners: Vec<OrganizationOwner>,
}

/// An action as `manage_owners` staff see it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, sqlx::FromRow)]
pub struct OwnerAction {
    pub owner_action_id: Uuid,
    pub organization_id: Uuid,
    pub kind: String,
    pub owner_user_id: Uuid,
    pub old_phone: Option<String>,
    pub new_phone: Option<String>,
    pub identity_check: String,
    pub reason: String,
    pub requested_by_user_id: Uuid,
    pub status: String,
    pub created_at: String,
    pub decided_by_user_id: Option<Uuid>,
    pub decided_at: Option<String>,
    pub ended_at: Option<String>,
    pub lapse_reason: Option<String>,
}

/// The organization a staff command acts on, found by what `sql` selects for
/// `id`, or the refusal that keeps nothing.
async fn target(
    pool: &PgPool,
    signed_in: &SignedIn,
    sql: &'static str,
    id: Uuid,
    not_found: &'static str,
) -> Result<OrganizationId, CommandError> {
    let mut read = ReadTx::<Shared>::begin_user(pool, signed_in).await?;
    let staff: bool = read.fetch_scalar(sqlx::query_scalar(HOLDS)).await?;
    let found: Option<(Uuid,)> = if staff {
        read.fetch_optional(sqlx::query_as(sql).bind(id)).await?
    } else {
        None
    };
    read.finish().await?;
    if !staff {
        return Err(CommandError::Refused("not_permitted"));
    }
    found
        .and_then(|(org,)| OrganizationId::try_from(org).ok())
        .ok_or(CommandError::Refused(not_found))
}

const ORGANIZATION_BY_ID: &str = "SELECT id FROM shared.organizations WHERE id = $1";
const ORGANIZATION_OF_ACTION: &str =
    "SELECT organization_id FROM shared.owner_actions WHERE id = $1";

/// Inside a command: locks the organization, so its actions are taken one at
/// a time, and checks the scope again.
async fn lock_for_staff(tx: &mut CommandTx<Shared>) -> Result<bool, sqlx::Error> {
    let org = tx.organization_id().as_uuid();
    tx.fetch_optional::<(Uuid,)>(
        sqlx::query_as("SELECT id FROM shared.organizations WHERE id = $1 FOR UPDATE").bind(org),
    )
    .await?;
    tx.fetch_scalar(sqlx::query_scalar(HOLDS)).await
}

/// Whether the staff member belongs to the organization, in any role and even
/// while suspended: then they neither ask nor decide (decided by Mwapsam
/// 2 Jan 2027).
async fn belongs_here(tx: &mut CommandTx<Shared>, staff: Uuid) -> Result<bool, sqlx::Error> {
    tx.fetch_scalar(
        sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM organization.member_permissions_v1 \
                            WHERE user_id = $1)",
        )
        .bind(staff),
    )
    .await
}

/// Whether the organization's Owners still allow the change: exactly two
/// active ones to suspend or remove one, and only this one to move a number.
fn refused_by_owners(
    owners: &[OrganizationOwner],
    owner: Uuid,
    moving: bool,
) -> Option<&'static str> {
    if !owners.iter().any(|o| o.user_id == owner) {
        Some("owner_not_found")
    } else if moving && owners.len() != 1 {
        Some("not_sole_owner")
    } else if !moving && owners.len() != 2 {
        Some("not_two_owners")
    } else {
        None
    }
}

/// Whether a number belongs to any account already.
async fn in_use(tx: &mut CommandTx<Shared>, phone: &str) -> Result<bool, sqlx::Error> {
    tx.fetch_scalar(
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM shared.user_by_phone($1))")
            .bind(phone.to_owned()),
    )
    .await
}

/// An organization's name and its active Owners with their numbers, for the
/// identity check; only for `manage_owners` staff (`not_permitted`).
pub async fn organization_owners(
    pool: &PgPool,
    signed_in: &SignedIn,
    organization: Uuid,
) -> Result<OrganizationOwners, CommandError> {
    let found = target(
        pool,
        signed_in,
        ORGANIZATION_BY_ID,
        organization,
        "organization_not_found",
    );
    let organization_id = found.await?;
    let mut read = ReadTx::<Shared>::begin_staff(pool, signed_in, organization_id).await?;
    let owners = read.fetch_all(sqlx::query_as(OWNERS)).await?;
    let (legal_name, trading_name): (String, Option<String>) = read
        .fetch_optional(
            sqlx::query_as(
                "SELECT legal_name, trading_name FROM shared.organizations WHERE id = $1",
            )
            .bind(organization),
        )
        .await?
        .ok_or(sqlx::Error::RowNotFound)?;
    read.finish().await?;
    Ok(OrganizationOwners {
        organization_id: organization,
        legal_name,
        trading_name,
        owners,
    })
}

/// `request_owner_action`: staff ask to suspend or remove one of exactly two
/// active Owners, or to move a sole Owner to a new number, and say how they
/// checked the person's identity. Nothing changes until another staff member
/// approves. Stored refusals: `not_permitted`, `own_account`,
/// `own_business`, `owner_not_found`, `not_two_owners`, `not_sole_owner`, `phone_in_use`,
/// `owner_action_open` (one at a time for an organization).
pub async fn request_owner_action(
    pool: &PgPool,
    signed_in: &SignedIn,
    key: IdempotencyKey,
    correlation_id: &str,
    organization: Uuid,
    request: &OwnerActionRequest,
) -> Result<Completed, CommandError> {
    let found = target(
        pool,
        signed_in,
        ORGANIZATION_BY_ID,
        organization,
        "organization_not_found",
    );
    let organization_id = found.await?;
    let command = Command::new(
        "request_owner_action",
        key,
        Fingerprint::new(1, &request.canonical()),
        correlation_id,
    )
    .sensitive()
    .target("user", request.owner_user_id());
    let staff = signed_in.user_id();
    CommandTx::run_for_invitee(
        pool,
        signed_in,
        organization_id,
        command,
        move |tx: &mut CommandTx<Shared>| {
            let request = request.clone();
            Box::pin(async move {
                let refuse = |code| Ok(Decision::Refuse { code });
                if !lock_for_staff(tx).await? {
                    return refuse("not_permitted");
                }
                let owner = request.owner_user_id();
                if owner == staff {
                    return refuse("own_account");
                }
                if belongs_here(tx, staff).await? {
                    return refuse("own_business");
                }
                let new_phone = match request.change() {
                    OwnerChange::MoveNumber { new_phone } => Some(new_phone.as_str().to_owned()),
                    OwnerChange::Suspend | OwnerChange::Remove => None,
                };
                let owners: Vec<OrganizationOwner> = tx.fetch_all(sqlx::query_as(OWNERS)).await?;
                if let Some(code) = refused_by_owners(&owners, owner, new_phone.is_some()) {
                    return refuse(code);
                }
                let mut old_phone = None;
                if let Some(new) = &new_phone {
                    if in_use(tx, new).await? {
                        return refuse("phone_in_use");
                    }
                    old_phone = owners.into_iter().find_map(|o| o.phone_e164);
                    if old_phone.is_none() {
                        return refuse("owner_not_found");
                    }
                }
                let id = new_id();
                let inserted: Option<(Uuid,)> = tx
                    .fetch_optional(
                        sqlx::query_as(
                            "INSERT INTO shared.owner_actions \
                             (id, organization_id, kind, owner_user_id, old_phone_e164, \
                              new_phone_e164, identity_check, reason, requested_by_user_id, \
                              status, created_at, version) \
                             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, 'pending', \
                                     clock_timestamp(), 1) \
                             ON CONFLICT (organization_id) WHERE status IN ('pending', 'approved') \
                             DO NOTHING RETURNING id",
                        )
                        .bind(id)
                        .bind(tx.organization_id().as_uuid())
                        .bind(request.change().as_str())
                        .bind(owner)
                        .bind(old_phone)
                        .bind(new_phone)
                        .bind(request.identity_check().as_str())
                        .bind(request.reason().to_owned())
                        .bind(staff),
                    )
                    .await?;
                if inserted.is_none() {
                    return refuse("owner_action_open");
                }
                Ok(Decision::Commit {
                    result: json!({ "owner_action_id": id, "status": "pending" }),
                    audit: Audit::new("request_owner_action", "owner_action", id)
                        .reason(request.reason().to_owned()),
                    events: vec![],
                })
            })
        },
    )
    .await
}

/// An action's kind, Owner, requester, status and version.
type Found = (String, Uuid, Uuid, String, i32);

/// Read under the organization's lock (`lock_for_staff`).
async fn find_action(
    tx: &mut CommandTx<Shared>,
    action: Uuid,
) -> Result<Option<Found>, sqlx::Error> {
    let org = tx.organization_id().as_uuid();
    tx.fetch_optional(
        sqlx::query_as(
            "SELECT kind, owner_user_id, requested_by_user_id, status, version \
             FROM shared.owner_actions WHERE id = $1 AND organization_id = $2",
        )
        .bind(action)
        .bind(org),
    )
    .await
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Answer {
    Approve,
    Reject,
    Withdraw,
}

impl Answer {
    fn kind(self) -> &'static str {
        match self {
            Self::Approve => "approve_owner_action",
            Self::Reject => "reject_owner_action",
            Self::Withdraw => "withdraw_owner_action",
        }
    }
}

/// `approve_owner_action`: a second staff member approves, never the one who
/// asked nor the Owner concerned (`self_approval`), nor anyone who belongs to
/// the business (`own_business`). The Owners are checked
/// again. A number moves now (`applied`); a suspension or removal is
/// `approved` and organization carries it out, rechecking under its own lock.
/// Stored refusals also: `owner_action_not_pending`, `owner_not_found`,
/// `not_two_owners`, `not_sole_owner`, `phone_in_use`,
/// `number_already_changed`; the action then stays pending.
pub async fn approve_owner_action(
    pool: &PgPool,
    signed_in: &SignedIn,
    key: IdempotencyKey,
    correlation_id: &str,
    action: Uuid,
) -> Result<Completed, CommandError> {
    let (answer, reason) = (Answer::Approve, None);
    decide(pool, signed_in, key, correlation_id, action, answer, reason).await
}

/// `reject_owner_action`: a second staff member turns it down, with a reason
/// kept in the audit record. Refused as approving is: `self_approval`,
/// `own_business`, `owner_action_not_pending`.
pub async fn reject_owner_action(
    pool: &PgPool,
    signed_in: &SignedIn,
    key: IdempotencyKey,
    correlation_id: &str,
    action: Uuid,
    reason: &EndReason,
) -> Result<Completed, CommandError> {
    let (answer, reason) = (Answer::Reject, Some(reason));
    decide(pool, signed_in, key, correlation_id, action, answer, reason).await
}

/// `withdraw_owner_action`: the staff member who asked takes it back
/// (`not_permitted` for anyone else).
pub async fn withdraw_owner_action(
    pool: &PgPool,
    signed_in: &SignedIn,
    key: IdempotencyKey,
    correlation_id: &str,
    action: Uuid,
) -> Result<Completed, CommandError> {
    let (answer, reason) = (Answer::Withdraw, None);
    decide(pool, signed_in, key, correlation_id, action, answer, reason).await
}

async fn decide(
    pool: &PgPool,
    signed_in: &SignedIn,
    key: IdempotencyKey,
    correlation_id: &str,
    action: Uuid,
    answer: Answer,
    reason: Option<&EndReason>,
) -> Result<Completed, CommandError> {
    let found = target(
        pool,
        signed_in,
        ORGANIZATION_OF_ACTION,
        action,
        "owner_action_not_found",
    );
    let organization_id = found.await?;
    let reason = reason.map(|r| r.as_str().to_owned());
    let mut canonical = action.as_bytes().to_vec();
    canonical.extend_from_slice(reason.as_deref().unwrap_or_default().as_bytes());
    let command = Command::new(
        answer.kind(),
        key,
        Fingerprint::new(1, &canonical),
        correlation_id,
    )
    .sensitive()
    .target("owner_action", action);
    let staff = signed_in.user_id();
    CommandTx::run_for_invitee(
        pool,
        signed_in,
        organization_id,
        command,
        move |tx: &mut CommandTx<Shared>| {
            let reason = reason.clone();
            Box::pin(async move {
                let refuse = |code| Ok(Decision::Refuse { code });
                if !lock_for_staff(tx).await? {
                    return refuse("not_permitted");
                }
                let Some((kind, owner, requester, status, version)) =
                    find_action(tx, action).await?
                else {
                    return refuse("owner_action_not_found");
                };
                if answer == Answer::Withdraw && staff != requester {
                    return refuse("not_permitted");
                }
                if answer != Answer::Withdraw && (staff == requester || staff == owner) {
                    return refuse("self_approval");
                }
                if answer != Answer::Withdraw && belongs_here(tx, staff).await? {
                    return refuse("own_business");
                }
                if status != "pending" {
                    return refuse("owner_action_not_pending");
                }
                let moving = kind == "move_number";
                let to = match answer {
                    Answer::Withdraw => "withdrawn",
                    Answer::Reject => "rejected",
                    Answer::Approve => {
                        let owners: Vec<OrganizationOwner> =
                            tx.fetch_all(sqlx::query_as(OWNERS)).await?;
                        if let Some(code) = refused_by_owners(&owners, owner, moving) {
                            return refuse(code);
                        }
                        if moving {
                            if let Some(code) = move_number(tx, action).await? {
                                return refuse(code);
                            }
                            "applied"
                        } else {
                            "approved"
                        }
                    }
                };
                tx.execute(
                    sqlx::query(
                        "WITH t AS (SELECT clock_timestamp() AS at) \
                         UPDATE shared.owner_actions SET status = $2, version = version + 1, \
                             decided_by_user_id = CASE WHEN $2 <> 'withdrawn' THEN $3 END, \
                             decided_at = CASE WHEN $2 <> 'withdrawn' THEN t.at END, \
                             ended_at = CASE WHEN $2 <> 'approved' THEN t.at END \
                         FROM t WHERE id = $1",
                    )
                    .bind(action)
                    .bind(to)
                    .bind(staff),
                )
                .await?;
                let events = if to == "approved" {
                    vec![Event::new(
                        "owner_action.approved",
                        1,
                        "owner_action",
                        action,
                        i64::from(version) + 1,
                        json!({
                            "owner_action_id": action,
                            "kind": kind,
                            "owner_user_id": owner,
                        }),
                    )]
                } else {
                    vec![]
                };
                let mut audit = Audit::new(answer.kind(), "owner_action", action);
                if let Some(reason) = reason {
                    audit = audit.reason(reason);
                }
                Ok(Decision::Commit {
                    result: json!({ "owner_action_id": action, "kind": kind, "status": to }),
                    audit,
                    events,
                })
            })
        },
    )
    .await
}

/// Moves the number: `None` once moved, or the refusal.
async fn move_number(
    tx: &mut CommandTx<Shared>,
    action: Uuid,
) -> Result<Option<&'static str>, sqlx::Error> {
    let outcome: String = tx
        .fetch_scalar(sqlx::query_scalar("SELECT shared.move_owner_number($1)").bind(action))
        .await?;
    Ok(match outcome.as_str() {
        "moved" => None,
        "not_permitted" => Some("not_permitted"),
        "self_approval" => Some("self_approval"),
        "not_sole_owner" => Some("not_sole_owner"),
        "phone_in_use" => Some("phone_in_use"),
        "number_already_changed" => Some("number_already_changed"),
        _ => Some("owner_action_not_pending"),
    })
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

/// The newest actions, in every organization; only for `manage_owners` staff
/// (`not_permitted`).
pub async fn owner_actions(
    pool: &PgPool,
    signed_in: &SignedIn,
) -> Result<Vec<OwnerAction>, CommandError> {
    let mut read = ReadTx::<Shared>::begin_user(pool, signed_in).await?;
    let staff: bool = read.fetch_scalar(sqlx::query_scalar(HOLDS)).await?;
    if !staff {
        read.finish().await?;
        return Err(CommandError::Refused("not_permitted"));
    }
    let actions = read
        .fetch_all(
            sqlx::query_as(concat!(
                "SELECT id AS owner_action_id, organization_id, kind, owner_user_id, \
                 old_phone_e164 AS old_phone, new_phone_e164 AS new_phone, identity_check, \
                 reason, requested_by_user_id, status, ",
                utc!("created_at"),
                " AS created_at, decided_by_user_id, ",
                utc!("decided_at"),
                " AS decided_at, ",
                utc!("ended_at"),
                " AS ended_at, lapse_reason FROM shared.owner_actions \
                 ORDER BY owner_actions.created_at DESC, id DESC LIMIT $1"
            ))
            .bind(LIST_LIMIT),
        )
        .await?;
    read.finish().await?;
    Ok(actions)
}

/// The two numbers to text once a number has moved: the old one, then the
/// new one. `None` unless `action` is a move that was made.
pub async fn moved_numbers(
    pool: &PgPool,
    signed_in: &SignedIn,
    action: Uuid,
) -> Result<Option<(PhoneE164, PhoneE164)>, sqlx::Error> {
    let mut read = ReadTx::<Shared>::begin_user(pool, signed_in).await?;
    let found: Option<(String, String)> = read
        .fetch_optional(
            sqlx::query_as(
                "SELECT old_phone_e164, new_phone_e164 FROM shared.owner_actions \
                 WHERE id = $1 AND kind = 'move_number' AND status = 'applied'",
            )
            .bind(action),
        )
        .await?;
    read.finish().await?;
    Ok(found
        .and_then(|(old, new)| Some((PhoneE164::parse(&old).ok()?, PhoneE164::parse(&new).ok()?))))
}

/// Once a number has moved, the phones of the other active Owners of every
/// business the moved person belongs to, for texting; each once. Only the
/// staff member who approved the move gets any.
pub async fn co_owner_phones(
    pool: &PgPool,
    signed_in: &SignedIn,
    action: Uuid,
) -> Result<Vec<PhoneE164>, sqlx::Error> {
    let mut read = ReadTx::<Shared>::begin_user(pool, signed_in).await?;
    let phones: Vec<(String,)> = read
        .fetch_all(sqlx::query_as("SELECT shared.co_owner_phones($1)").bind(action))
        .await?;
    read.finish().await?;
    Ok(phones
        .iter()
        .filter_map(|(phone,)| PhoneE164::parse(phone).ok())
        .collect())
}

/// `end_owner_action`: organization's answer to an approved suspension or
/// removal (`owner_action.ended`): `applied`, or `lapsed` with why.
pub(crate) async fn end_owner_action(
    pool: &PgPool,
    organization_id: OrganizationId,
    event_id: Uuid,
    correlation_id: &str,
    action: Uuid,
    lapse_reason: Option<String>,
) -> Result<Completed, CommandError> {
    let mut canonical = action.as_bytes().to_vec();
    canonical.extend_from_slice(lapse_reason.as_deref().unwrap_or_default().as_bytes());
    let command = SystemCommand::new(
        "end_owner_action",
        event_id,
        Fingerprint::new(1, &canonical),
        correlation_id,
    );
    CommandTx::run_system(
        pool,
        organization_id,
        command,
        move |tx: &mut CommandTx<Shared>| {
            let lapse_reason = lapse_reason.clone();
            Box::pin(async move {
                let status = if lapse_reason.is_some() {
                    "lapsed"
                } else {
                    "applied"
                };
                let ended: Option<(Uuid,)> = tx
                    .fetch_optional(
                        sqlx::query_as(
                            "UPDATE shared.owner_actions SET status = $2, lapse_reason = $3, \
                             ended_at = clock_timestamp(), version = version + 1 \
                             WHERE id = $1 AND status = 'approved' RETURNING id",
                        )
                        .bind(action)
                        .bind(status)
                        .bind(lapse_reason),
                    )
                    .await?;
                if ended.is_none() {
                    return Ok(Decision::Refuse {
                        code: "owner_action_not_approved",
                    });
                }
                Ok(Decision::Commit {
                    result: json!({ "owner_action_id": action, "status": status }),
                    audit: Audit::new("end_owner_action", "owner_action", action),
                    events: vec![],
                })
            })
        },
    )
    .await
}
