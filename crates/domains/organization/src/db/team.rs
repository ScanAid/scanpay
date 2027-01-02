//! The team (Organization Draft 0.4 §3, §5.2; DEC-31; decided by Mwapsam
//! 19 Dec 2026): invitations by phone that the invitee accepts, role
//! changes, and suspending, reinstating and removing members. Every change
//! locks the organization's access head first (0.4 §5.0), writes its history
//! row and moves the head by one, and publishes its event; shared ends a
//! member's cashier sessions when a change takes tills away from them.

use scanpay_tx::{
    Audit, Command, CommandError, CommandTx, Completed, Decision, Event, Fingerprint, ReadTx,
    SignedIn, SystemCommand, domain::Organization,
};
use scanpay_types::{IdempotencyKey, OrganizationId, PhoneE164, new_id};
use serde::Serialize;
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use crate::domain::team::{Gate, OwnerEndingGate, Role, gate, owner_ending_gate};

/// Invitations last 7 days (Proposed).
const INVITATION_DAYS: &str = "7 days";

/// Creates the head if missing, then locks it.
async fn lock_head(tx: &mut CommandTx<Organization>) -> Result<(), sqlx::Error> {
    let org = tx.organization_id().as_uuid();
    tx.execute(
        sqlx::query(
            "INSERT INTO organization.org_access_heads \
             (organization_id, aggregate_version, created_at) \
             VALUES ($1, 0, clock_timestamp()) ON CONFLICT DO NOTHING",
        )
        .bind(org),
    )
    .await?;
    tx.fetch_scalar::<i64>(
        sqlx::query_scalar(
            "SELECT aggregate_version FROM organization.org_access_heads \
             WHERE organization_id = $1 FOR UPDATE",
        )
        .bind(org),
    )
    .await?;
    Ok(())
}

/// Moves the head by one; returns its new version, the event's.
async fn bump_head(tx: &mut CommandTx<Organization>) -> Result<i64, sqlx::Error> {
    let org = tx.organization_id().as_uuid();
    tx.fetch_scalar(
        sqlx::query_scalar(
            "UPDATE organization.org_access_heads SET aggregate_version = aggregate_version + 1 \
             WHERE organization_id = $1 RETURNING aggregate_version",
        )
        .bind(org),
    )
    .await
}

/// Whether `user` is an active member holding `permission`.
async fn holds(
    tx: &mut CommandTx<Organization>,
    user: Uuid,
    permission: &str,
) -> Result<bool, sqlx::Error> {
    tx.fetch_scalar(
        sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM organization.member_permissions_v1 \
             WHERE user_id = $1 AND permission_code = $2 AND membership_status = 'active')",
        )
        .bind(user)
        .bind(permission.to_owned()),
    )
    .await
}

/// The organization's active Owners.
async fn active_owners(tx: &mut CommandTx<Organization>) -> Result<i64, sqlx::Error> {
    tx.fetch_scalar(sqlx::query_scalar(
        "SELECT count(*) FROM organization.memberships \
         WHERE status = 'active' AND role_code = 'owner'",
    ))
    .await
}

/// Makes room for a request about this member or phone (`invitation`):
/// `None` while another is open. One that nobody decided in seven days ends
/// `expired` here, and the caller publishes the `role_change.expired`
/// returned, on which workflow ends its approval. The caller holds the
/// head's lock.
async fn make_room(
    tx: &mut CommandTx<Organization>,
    membership: Option<Uuid>,
    phone: Option<&str>,
) -> Result<Option<Vec<Event>>, sqlx::Error> {
    let pending: Option<(Uuid, bool)> = tx
        .fetch_optional(
            sqlx::query_as(
                "SELECT id, created_at <= clock_timestamp() - interval '7 days' \
                 FROM organization.role_change_requests \
                 WHERE status = 'pending' \
                   AND (membership_id = $1 OR phone_e164 = $2) FOR UPDATE",
            )
            .bind(membership)
            .bind(phone.map(str::to_owned)),
        )
        .await?;
    match pending {
        None => Ok(Some(vec![])),
        Some((_, false)) => Ok(None),
        Some((id, true)) => {
            let version = end_request(tx, id, "expired", None, None).await?;
            Ok(Some(vec![request_over("role_change.expired", id, version)]))
        }
    }
}

/// A request that ended with no decision: `role_change.withdrawn` or
/// `role_change.expired`.
fn request_over(event_type: &'static str, request_id: Uuid, version: i32) -> Event {
    Event::new(
        event_type,
        1,
        "role_change_request",
        request_id,
        i64::from(version),
        json!({ "request_id": request_id }),
    )
}

/// What a role-change request is about.
struct Requested<'a> {
    /// `role_change`, `invitation`, `suspend` or `remove`.
    kind: &'static str,
    membership: Option<(Uuid, Uuid, Role)>,
    phone: Option<&'a str>,
    to: Role,
    requester: Uuid,
}

/// Opens a pending request for an independent Owner (TEAM-05) and publishes
/// `role_change.requested`, which names no phone, after `events`.
async fn open_request(
    tx: &mut CommandTx<Organization>,
    requested: Requested<'_>,
    mut events: Vec<Event>,
) -> Result<Decision, sqlx::Error> {
    let org = tx.organization_id().as_uuid();
    let id = new_id();
    let kind = requested.kind;
    let (membership, subject_user, from) = match requested.membership {
        Some((membership, user, from)) => (Some(membership), Some(user), Some(from.code())),
        None => (None, None, None),
    };
    // To the microsecond: workflow counts the seven days from this instant.
    let requested_at: String = tx
        .fetch_scalar(
            sqlx::query_scalar(
                "INSERT INTO organization.role_change_requests \
                 (id, organization_id, kind, membership_id, from_role_code, phone_e164, \
                  to_role_code, requested_by_user_id, status, created_at, version) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, 'pending', clock_timestamp(), 1) \
                 RETURNING to_char(created_at AT TIME ZONE 'UTC', \
                                   'YYYY-MM-DD\"T\"HH24:MI:SS.US\"Z\"')",
            )
            .bind(id)
            .bind(org)
            .bind(kind)
            .bind(membership)
            .bind(from)
            .bind(requested.phone.map(str::to_owned))
            .bind(requested.to.code())
            .bind(requested.requester),
        )
        .await?;
    events.push(Event::new(
        "role_change.requested",
        1,
        "role_change_request",
        id,
        1,
        json!({
            "request_id": id,
            "kind": kind,
            "membership_id": membership,
            "subject_user_id": subject_user,
            "from_role_code": from,
            "to_role_code": requested.to.code(),
            "requested_by_user_id": requested.requester,
            "requested_at": requested_at,
        }),
    ));
    Ok(Decision::Commit {
        result: json!({
            "status": "pending_approval",
            "request_id": id,
            "membership_id": membership,
            "role_code": requested.to.code(),
        }),
        audit: Audit::new("request_role_change", "role_change_request", id),
        events,
    })
}

/// Whether the command's own action-bound step-up was there to consume
/// (CR-5): `None` if it was, the refusal if not.
async fn stepped_up(tx: &mut CommandTx<Organization>) -> Result<Option<Decision>, sqlx::Error> {
    Ok(if tx.consume_step_up().await? {
        None
    } else {
        Some(Decision::Refuse {
            code: "step_up_required",
        })
    })
}

/// Writes a pending invitation for 7 days; returns its id and expiry.
async fn insert_invitation(
    tx: &mut CommandTx<Organization>,
    phone: &str,
    role: Role,
    inviter: Uuid,
) -> Result<(Uuid, String), sqlx::Error> {
    let org = tx.organization_id().as_uuid();
    let id = new_id();
    let expires_at: String = tx
        .fetch_scalar(
            sqlx::query_scalar(concat!(
                "INSERT INTO organization.invitations \
                 (id, organization_id, organization_name, phone_e164, role_code, \
                  status, invited_by_user_id, created_at, expires_at, version) \
                 SELECT $1, $2, coalesce(nullif(o.trading_name, ''), o.legal_name), \
                        $3, $4, 'pending', $5, t.at, t.at + $6::interval, 1 \
                 FROM shared.organization_v1 o, \
                      (SELECT clock_timestamp() AS at) t \
                 RETURNING to_char(expires_at AT TIME ZONE 'UTC', ",
                "'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"')"
            ))
            .bind(id)
            .bind(org)
            .bind(phone.to_owned())
            .bind(role.code())
            .bind(inviter)
            .bind(INVITATION_DAYS),
        )
        .await?;
    Ok((id, expires_at))
}

/// A pending invitation for `phone`: `Some(true)` if it has expired, after
/// marking it expired so a new one can replace it; `Some(false)` if live.
async fn pending_invitation(
    tx: &mut CommandTx<Organization>,
    phone: &str,
) -> Result<Option<bool>, sqlx::Error> {
    let org = tx.organization_id().as_uuid();
    let pending: Option<(Uuid, bool)> = tx
        .fetch_optional(
            sqlx::query_as(
                "SELECT id, expires_at <= clock_timestamp() \
                 FROM organization.invitations \
                 WHERE organization_id = $1 AND phone_e164 = $2 \
                   AND status = 'pending' FOR UPDATE",
            )
            .bind(org)
            .bind(phone.to_owned()),
        )
        .await?;
    if let Some((expired_id, true)) = pending {
        tx.execute(
            sqlx::query(
                "UPDATE organization.invitations SET status = 'expired', \
                 ended_at = clock_timestamp(), version = version + 1 \
                 WHERE id = $1",
            )
            .bind(expired_id),
        )
        .await?;
    }
    Ok(pending.map(|(_, expired)| expired))
}

/// `invite_member`: permission `team.manage_staff` for a Cashier or Viewer,
/// `team.manage` otherwise (DEC-31); sensitive. An Owner or Finance
/// invitation (TEAM-05, decided by Mwapsam 19 Dec 2026) needs the caller's
/// action-bound step-up: a sole Owner then invites directly; with two or
/// more active Owners it opens a role-change request for an independent
/// Owner instead (`"status": "pending_approval"`). Stored refusals:
/// `step_up_required`, `role_change_pending` (a pending request for this
/// phone), `invitation_pending` (one pending invitation per phone; an
/// expired one is marked expired and replaced). The result keeps no phone.
pub async fn invite_member(
    pool: &PgPool,
    signed_in: &SignedIn,
    key: IdempotencyKey,
    correlation_id: &str,
    phone: &PhoneE164,
    role: Role,
) -> Result<Completed, CommandError> {
    let canonical = format!("{}\n{}", phone.as_str(), role.code());
    let command = Command::new(
        "invite_member",
        key,
        Fingerprint::new(1, canonical.as_bytes()),
        correlation_id,
    )
    .sensitive();
    let inviter = signed_in.user_id();
    let phone = phone.as_str().to_owned();
    CommandTx::run_member(
        pool,
        signed_in,
        role.managed_with(),
        command,
        move |tx: &mut CommandTx<Organization>| {
            let phone = phone.clone();
            Box::pin(async move {
                lock_head(tx).await?;
                let owners = active_owners(tx).await?;
                let gated = gate(None, role, owners);
                let mut events = vec![];
                if gated != Gate::Direct {
                    let Some(ended) = make_room(tx, None, Some(&phone)).await? else {
                        return Ok(Decision::Refuse {
                            code: "role_change_pending",
                        });
                    };
                    events = ended;
                }
                if pending_invitation(tx, &phone).await? == Some(false) {
                    return Ok(Decision::Refuse {
                        code: "invitation_pending",
                    });
                }
                if gated != Gate::Direct
                    && let Some(refusal) = stepped_up(tx).await?
                {
                    return Ok(refusal);
                }
                if gated == Gate::OwnerApproval {
                    return open_request(
                        tx,
                        Requested {
                            kind: "invitation",
                            membership: None,
                            phone: Some(&phone),
                            to: role,
                            requester: inviter,
                        },
                        events,
                    )
                    .await;
                }
                let (id, expires_at) = insert_invitation(tx, &phone, role, inviter).await?;
                Ok(Decision::Commit {
                    result: json!({
                        "status": "applied",
                        "invitation_id": id,
                        "role_code": role.code(),
                        "expires_at": expires_at,
                    }),
                    audit: Audit::new("invite_member", "invitation", id),
                    events,
                })
            })
        },
    )
    .await
}

/// `revoke_invitation`: as `invite_member`'s permission for the invited
/// role; sensitive. Stored refusals: `invitation_not_found` (also another
/// organization's), `not_permitted` (a Manager and an invitation for a role
/// other than Cashier or Viewer), `invitation_not_pending`.
pub async fn revoke_invitation(
    pool: &PgPool,
    signed_in: &SignedIn,
    key: IdempotencyKey,
    correlation_id: &str,
    invitation_id: Uuid,
) -> Result<Completed, CommandError> {
    let command = Command::new(
        "revoke_invitation",
        key,
        Fingerprint::new(1, invitation_id.as_bytes()),
        correlation_id,
    )
    .sensitive()
    .target("invitation", invitation_id);
    let caller = signed_in.user_id();
    CommandTx::run_member(
        pool,
        signed_in,
        "team.manage_staff",
        command,
        move |tx: &mut CommandTx<Organization>| {
            Box::pin(async move {
                let org = tx.organization_id().as_uuid();
                let found: Option<(String, String)> = tx
                    .fetch_optional(
                        sqlx::query_as(
                            "SELECT role_code, status FROM organization.invitations \
                             WHERE id = $1 AND organization_id = $2 FOR UPDATE",
                        )
                        .bind(invitation_id)
                        .bind(org),
                    )
                    .await?;
                let Some((role, status)) = found else {
                    return Ok(Decision::Refuse {
                        code: "invitation_not_found",
                    });
                };
                let needed = Role::parse(&role)
                    .map_err(|_| sqlx::Error::Protocol("a stored role does not parse".into()))?
                    .managed_with();
                if !holds(tx, caller, needed).await? {
                    return Ok(Decision::Refuse {
                        code: "not_permitted",
                    });
                }
                if status != "pending" {
                    return Ok(Decision::Refuse {
                        code: "invitation_not_pending",
                    });
                }
                tx.execute(
                    sqlx::query(
                        "UPDATE organization.invitations SET status = 'revoked', \
                         ended_at = clock_timestamp(), ended_by_user_id = $2, \
                         version = version + 1 WHERE id = $1",
                    )
                    .bind(invitation_id)
                    .bind(caller),
                )
                .await?;
                Ok(Decision::Commit {
                    result: json!({ "invitation_id": invitation_id, "status": "revoked" }),
                    audit: Audit::new("revoke_invitation", "invitation", invitation_id),
                    events: vec![],
                })
            })
        },
    )
    .await
}

/// A pending invitation, as the organization lists it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, sqlx::FromRow)]
pub struct Invitation {
    pub invitation_id: Uuid,
    pub phone_e164: String,
    pub role_code: String,
    pub invited_by_user_id: Uuid,
    pub created_at: String,
    pub expires_at: String,
    pub expired: bool,
}

/// The organization's pending invitations, newest first, with `expired`
/// for those past their 7 days (permission `team.manage_staff`). At most
/// 500, unpaged.
pub async fn list_invitations(
    pool: &PgPool,
    signed_in: &SignedIn,
) -> Result<Vec<Invitation>, CommandError> {
    let mut tx =
        ReadTx::<Organization>::begin_member(pool, signed_in, Some("team.manage_staff")).await?;
    // The organization's own only: the caller may also see invitations to
    // their own phone from elsewhere. begin_member refused an unbound session.
    let organization = signed_in
        .organization()
        .map(|bound| bound.organization_id().as_uuid());
    let rows = tx
        .fetch_all(
            sqlx::query_as(
                "SELECT id AS invitation_id, phone_e164, role_code, invited_by_user_id, \
                    to_char(created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"') \
                        AS created_at, \
                    to_char(expires_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"') \
                        AS expires_at, \
                    expires_at <= clock_timestamp() AS expired \
             FROM organization.invitations \
             WHERE status = 'pending' \
               AND organization_id = $1 \
             ORDER BY created_at DESC, id LIMIT 500",
            )
            .bind(organization),
        )
        .await?;
    tx.finish().await?;
    Ok(rows)
}

/// An invitation to the signed-in user's own verified phone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, sqlx::FromRow)]
pub struct MyInvitation {
    pub invitation_id: Uuid,
    pub organization_id: Uuid,
    pub organization_name: String,
    pub role_code: String,
    pub created_at: String,
    pub expires_at: String,
}

/// The signed-in user's pending, unexpired invitations, newest first, in
/// any organization (no organization needs to be selected). At most 100.
pub async fn my_invitations(
    pool: &PgPool,
    signed_in: &SignedIn,
) -> Result<Vec<MyInvitation>, CommandError> {
    let mut tx = ReadTx::<Organization>::begin_user(pool, signed_in).await?;
    let rows = tx
        .fetch_all(sqlx::query_as(
            "SELECT id AS invitation_id, organization_id, organization_name, role_code, \
                    to_char(created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"') \
                        AS created_at, \
                    to_char(expires_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"') \
                        AS expires_at \
             FROM organization.invitations \
             WHERE status = 'pending' AND expires_at > clock_timestamp() \
             ORDER BY created_at DESC, id LIMIT 100",
        ))
        .await?;
    tx.finish().await?;
    Ok(rows)
}

/// `accept_invitation`: the signed-in holder of the invited phone joins the
/// organization with the invited role. The organization is the one of the
/// invitation the user's own read finds (addressed to their verified phone,
/// or accepted by them), never from the request; not found is refused
/// `invitation_not_found` unstored. Then, locked and rechecked, stored
/// refusals: `invitation_not_found`, `invitation_not_pending`,
/// `invitation_expired`, `organization_inactive`, `already_member` (a live
/// membership there already). Publishes `membership.activated` naming the
/// invitation.
pub async fn accept_invitation(
    pool: &PgPool,
    signed_in: &SignedIn,
    key: IdempotencyKey,
    correlation_id: &str,
    invitation_id: Uuid,
) -> Result<Completed, CommandError> {
    let mut read = ReadTx::<Organization>::begin_user(pool, signed_in).await?;
    let found: Option<(Uuid,)> = read
        .fetch_optional(
            sqlx::query_as("SELECT organization_id FROM organization.invitations WHERE id = $1")
                .bind(invitation_id),
        )
        .await?;
    read.finish().await?;
    let Some(Ok(organization_id)) =
        found.map(|(org,)| scanpay_types::OrganizationId::try_from(org))
    else {
        return Err(CommandError::Refused("invitation_not_found"));
    };
    let command = Command::new(
        "accept_invitation",
        key,
        Fingerprint::new(1, invitation_id.as_bytes()),
        correlation_id,
    );
    let (user, session) = (signed_in.user_id(), signed_in.session_id());
    CommandTx::run_for_invitee(
        pool,
        signed_in,
        organization_id,
        command,
        move |tx: &mut CommandTx<Organization>| {
            Box::pin(async move {
                let org = tx.organization_id().as_uuid();
                lock_head(tx).await?;
                let invitation: Option<(String, String, bool)> = tx
                    .fetch_optional(
                        sqlx::query_as(
                            "SELECT role_code, status, expires_at <= clock_timestamp() \
                             FROM organization.invitations \
                             WHERE id = $1 AND organization_id = $2 \
                               AND phone_e164 IN \
                                   (SELECT value_e164 FROM shared.user_identifiers_v1) \
                             FOR UPDATE",
                        )
                        .bind(invitation_id)
                        .bind(org),
                    )
                    .await?;
                let Some((role, status, expired)) = invitation else {
                    return Ok(Decision::Refuse {
                        code: "invitation_not_found",
                    });
                };
                if status != "pending" {
                    return Ok(Decision::Refuse {
                        code: "invitation_not_pending",
                    });
                }
                if expired {
                    return Ok(Decision::Refuse {
                        code: "invitation_expired",
                    });
                }
                let organization: Option<String> = tx
                    .fetch_optional(sqlx::query_as::<_, (String,)>(
                        "SELECT status FROM shared.organization_v1",
                    ))
                    .await?
                    .map(|(s,)| s);
                if organization.as_deref() != Some("active") {
                    return Ok(Decision::Refuse {
                        code: "organization_inactive",
                    });
                }
                let member: bool = tx
                    .fetch_scalar(
                        sqlx::query_scalar(
                            "SELECT EXISTS (SELECT 1 FROM organization.memberships \
                             WHERE user_id = $1 AND status IN ('active', 'suspended'))",
                        )
                        .bind(user),
                    )
                    .await?;
                if member {
                    return Ok(Decision::Refuse {
                        code: "already_member",
                    });
                }
                let membership = new_id();
                tx.execute(
                    sqlx::query(
                        "WITH t AS (SELECT clock_timestamp() AS at), \
                              m AS (INSERT INTO organization.memberships \
                                    (id, organization_id, user_id, role_code, status, joined_at, \
                                     founding, version) \
                                    SELECT $1, $2, $3, $4, 'active', at, false, 1 FROM t) \
                         INSERT INTO organization.membership_transitions \
                             (id, organization_id, membership_id, membership_version, \
                              transition_type, to_status, to_role_code, reason_code, actor_kind, \
                              actor_user_id, actor_membership_id, session_ref, occurred_at) \
                         SELECT $5, $2, $1, 1, 'activated', 'active', $4, 'invitation_accepted', \
                                'member', $3, $1, $6, at FROM t",
                    )
                    .bind(membership)
                    .bind(org)
                    .bind(user)
                    .bind(&role)
                    .bind(new_id())
                    .bind(session),
                )
                .await?;
                tx.execute(
                    sqlx::query(
                        "UPDATE organization.invitations SET status = 'accepted', \
                         ended_at = clock_timestamp(), ended_by_user_id = $2, \
                         membership_id = $3, version = version + 1 WHERE id = $1",
                    )
                    .bind(invitation_id)
                    .bind(user)
                    .bind(membership),
                )
                .await?;
                let version = bump_head(tx).await?;
                Ok(Decision::Commit {
                    result: json!({
                        "membership_id": membership,
                        "organization_id": org,
                        "role_code": role,
                    }),
                    audit: Audit::new("accept_invitation", "membership", membership),
                    events: vec![Event::new(
                        "membership.activated",
                        1,
                        "org_access",
                        org,
                        version,
                        json!({
                            "membership_id": membership,
                            "user_id": user,
                            "role_code": role,
                            "founding": false,
                            "invitation_id": invitation_id,
                        }),
                    )],
                })
            })
        },
    )
    .await
}

/// A live member, as the organization lists them. The phone is the one
/// they were invited on (none for the founder).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, sqlx::FromRow)]
pub struct Member {
    pub membership_id: Uuid,
    pub user_id: Uuid,
    /// The name they gave on signing up (PII); none if they gave none.
    pub display_name: Option<String>,
    pub role_code: String,
    pub status: String,
    pub founding: bool,
    pub joined_at: String,
    pub phone_e164: Option<String>,
    /// The member's home branch (U6): informational, never a limit.
    pub home_branch_id: Option<Uuid>,
}

/// The organization's live (active and suspended) members, oldest first
/// (permission `team.manage_staff`), those whose home branch is `branch`
/// when one is given. At most 500, unpaged.
pub async fn list_members(
    pool: &PgPool,
    signed_in: &SignedIn,
    branch: Option<Uuid>,
) -> Result<Vec<Member>, CommandError> {
    let mut tx =
        ReadTx::<Organization>::begin_member(pool, signed_in, Some("team.manage_staff")).await?;
    let rows = tx
        .fetch_all(
            sqlx::query_as(
                "SELECT m.id AS membership_id, m.user_id, n.display_name, \
                        m.role_code, m.status, m.founding, \
                        to_char(m.joined_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"') \
                            AS joined_at, \
                        i.phone_e164, h.branch_ref AS home_branch_id \
                 FROM organization.memberships m \
                 LEFT JOIN shared.member_names_v1 n ON n.user_id = m.user_id \
                 LEFT JOIN organization.invitations i \
                        ON i.membership_id = m.id AND i.organization_id = m.organization_id \
                 LEFT JOIN organization.member_home_branches h \
                        ON h.membership_id = m.id AND h.organization_id = m.organization_id \
                 WHERE m.status IN ('active', 'suspended') \
                   AND ($1::uuid IS NULL OR h.branch_ref = $1) \
                 ORDER BY m.joined_at, m.id LIMIT 500",
            )
            .bind(branch),
        )
        .await?;
    tx.finish().await?;
    Ok(rows)
}

/// A live membership, locked: its user, role and status.
type Target = (Uuid, String, String);

async fn lock_target(
    tx: &mut CommandTx<Organization>,
    membership_id: Uuid,
) -> Result<Option<Target>, sqlx::Error> {
    tx.fetch_optional(
        sqlx::query_as(
            "SELECT user_id, role_code, status FROM organization.memberships \
             WHERE id = $1 AND status IN ('active', 'suspended') FOR UPDATE",
        )
        .bind(membership_id),
    )
    .await
}

/// The caller's own active membership, for the history row.
async fn own_membership(tx: &mut CommandTx<Organization>, user: Uuid) -> Result<Uuid, sqlx::Error> {
    tx.fetch_scalar(
        sqlx::query_scalar(
            "SELECT id FROM organization.memberships WHERE user_id = $1 AND status = 'active'",
        )
        .bind(user),
    )
    .await
}

fn stored_role(code: &str) -> Result<Role, sqlx::Error> {
    Role::parse(code).map_err(|_| sqlx::Error::Protocol("a stored role does not parse".into()))
}

/// Who changes a role: a member themselves, or an independent Owner's
/// approval applied by the system (TEAM-05).
enum RoleActor {
    Member {
        user: Uuid,
        membership: Uuid,
        session: Uuid,
    },
    Approved {
        approval: Uuid,
    },
}

/// Sets a live membership's role, with its history row and
/// `membership.role_changed`. The last active Owner is kept by the
/// commit-time check.
async fn set_role(
    tx: &mut CommandTx<Organization>,
    membership_id: Uuid,
    user: Uuid,
    from: Role,
    to: Role,
    actor: RoleActor,
) -> Result<(Value, i64), sqlx::Error> {
    let org = tx.organization_id().as_uuid();
    let version: i32 = tx
        .fetch_scalar(
            sqlx::query_scalar(
                "UPDATE organization.memberships SET version = version + 1, \
                 role_code = $2 WHERE id = $1 RETURNING version",
            )
            .bind(membership_id)
            .bind(to.code()),
        )
        .await?;
    let (kind, actor_user, actor_membership, session, approval) = match actor {
        RoleActor::Member {
            user,
            membership,
            session,
        } => ("member", Some(user), Some(membership), Some(session), None),
        RoleActor::Approved { approval } => ("system", None, None, None, Some(approval)),
    };
    tx.execute(
        sqlx::query(
            "INSERT INTO organization.membership_transitions \
             (id, organization_id, membership_id, membership_version, \
              transition_type, from_role_code, to_role_code, reason_code, \
              actor_kind, actor_user_id, actor_membership_id, session_ref, \
              approval_request_ref, occurred_at) \
             VALUES ($1, $2, $3, $4, 'role_changed', $5, $6, 'role_changed', \
                     $7, $8, $9, $10, $11, clock_timestamp())",
        )
        .bind(new_id())
        .bind(org)
        .bind(membership_id)
        .bind(version)
        .bind(from.code())
        .bind(to.code())
        .bind(kind)
        .bind(actor_user)
        .bind(actor_membership)
        .bind(session)
        .bind(approval),
    )
    .await?;
    let head = bump_head(tx).await?;
    Ok((
        json!({
            "membership_id": membership_id,
            "user_id": user,
            "from_role_code": from.code(),
            "to_role_code": to.code(),
        }),
        head,
    ))
}

/// Moves a live membership to `to` (`suspended`, `active` or `revoked`),
/// with its history row, for `actor`. Returns `membership.status_changed`'s
/// payload and the head's new version.
#[allow(clippy::too_many_arguments)]
async fn set_status(
    tx: &mut CommandTx<Organization>,
    membership_id: Uuid,
    user: Uuid,
    role: &str,
    from: &str,
    to: &str,
    reason: &str,
    actor: RoleActor,
) -> Result<(Value, i64), sqlx::Error> {
    let org = tx.organization_id().as_uuid();
    let version: i32 = tx
        .fetch_scalar(
            sqlx::query_scalar(
                "UPDATE organization.memberships SET status = $2, \
                 version = version + 1 WHERE id = $1 RETURNING version",
            )
            .bind(membership_id)
            .bind(to),
        )
        .await?;
    let (kind, actor_user, actor_membership, session, approval) = match actor {
        RoleActor::Member {
            user,
            membership,
            session,
        } => ("member", Some(user), Some(membership), Some(session), None),
        RoleActor::Approved { approval } => ("system", None, None, None, Some(approval)),
    };
    tx.execute(
        sqlx::query(
            "INSERT INTO organization.membership_transitions \
             (id, organization_id, membership_id, membership_version, \
              transition_type, from_status, to_status, reason_code, actor_kind, \
              actor_user_id, actor_membership_id, session_ref, approval_request_ref, \
              occurred_at) \
             VALUES ($1, $2, $3, $4, 'status_changed', $5, $6, $7, $8, $9, $10, $11, \
                     $12, clock_timestamp())",
        )
        .bind(new_id())
        .bind(org)
        .bind(membership_id)
        .bind(version)
        .bind(from)
        .bind(to)
        .bind(reason)
        .bind(kind)
        .bind(actor_user)
        .bind(actor_membership)
        .bind(session)
        .bind(approval),
    )
    .await?;
    let head = bump_head(tx).await?;
    Ok((
        json!({
            "membership_id": membership_id,
            "user_id": user,
            "role_code": role,
            "from_status": from,
            "to_status": to,
        }),
        head,
    ))
}

fn status_changed(org: Uuid, head: i64, payload: Value) -> Event {
    Event::new(
        "membership.status_changed",
        1,
        "org_access",
        org,
        head,
        payload,
    )
}

fn role_changed(org: Uuid, head: i64, payload: Value) -> Event {
    Event::new(
        "membership.role_changed",
        1,
        "org_access",
        org,
        head,
        payload,
    )
}

/// `change_member_role`: permission `team.manage_staff` when both roles are
/// Cashier or Viewer, `team.manage` otherwise; sensitive. A change to or
/// from Owner or Finance (TEAM-05, decided by Mwapsam 19 Dec 2026) needs
/// the caller's action-bound step-up: a sole active Owner then changes the
/// role directly; with two or more it opens a role-change request for an
/// independent Owner (`"status": "pending_approval"`), applied by
/// [`apply_role_change`]. Stored refusals: `member_not_found` (no live
/// membership, also another organization's), `own_membership`,
/// `not_permitted`, `role_unchanged`, `role_change_pending`,
/// `step_up_required`. Publishes `membership.role_changed` or
/// `role_change.requested`. The last active Owner is kept by the
/// commit-time check.
pub async fn change_member_role(
    pool: &PgPool,
    signed_in: &SignedIn,
    key: IdempotencyKey,
    correlation_id: &str,
    membership_id: Uuid,
    role: Role,
) -> Result<Completed, CommandError> {
    let mut canonical = membership_id.as_bytes().to_vec();
    canonical.extend_from_slice(role.code().as_bytes());
    let command = Command::new(
        "change_member_role",
        key,
        Fingerprint::new(1, &canonical),
        correlation_id,
    )
    .sensitive()
    .target("membership", membership_id);
    let (caller, session) = (signed_in.user_id(), signed_in.session_id());
    CommandTx::run_member(
        pool,
        signed_in,
        "team.manage_staff",
        command,
        move |tx: &mut CommandTx<Organization>| {
            Box::pin(async move {
                let org = tx.organization_id().as_uuid();
                lock_head(tx).await?;
                let Some((user, from, _status)) = lock_target(tx, membership_id).await? else {
                    return Ok(Decision::Refuse {
                        code: "member_not_found",
                    });
                };
                if user == caller {
                    return Ok(Decision::Refuse {
                        code: "own_membership",
                    });
                }
                let from_role = stored_role(&from)?;
                for needed in [from_role.managed_with(), role.managed_with()] {
                    if !holds(tx, caller, needed).await? {
                        return Ok(Decision::Refuse {
                            code: "not_permitted",
                        });
                    }
                }
                if role == from_role {
                    return Ok(Decision::Refuse {
                        code: "role_unchanged",
                    });
                }
                let gated = gate(Some(from_role), role, active_owners(tx).await?);
                let mut events = vec![];
                if gated != Gate::Direct {
                    let Some(ended) = make_room(tx, Some(membership_id), None).await? else {
                        return Ok(Decision::Refuse {
                            code: "role_change_pending",
                        });
                    };
                    events = ended;
                    if let Some(refusal) = stepped_up(tx).await? {
                        return Ok(refusal);
                    }
                }
                if gated == Gate::OwnerApproval {
                    return open_request(
                        tx,
                        Requested {
                            kind: "role_change",
                            membership: Some((membership_id, user, from_role)),
                            phone: None,
                            to: role,
                            requester: caller,
                        },
                        events,
                    )
                    .await;
                }
                let membership = own_membership(tx, caller).await?;
                let actor = RoleActor::Member {
                    user: caller,
                    membership,
                    session,
                };
                let (payload, head) =
                    set_role(tx, membership_id, user, from_role, role, actor).await?;
                events.push(role_changed(org, head, payload));
                Ok(Decision::Commit {
                    result: json!({
                        "status": "applied",
                        "membership_id": membership_id,
                        "role_code": role.code(),
                    }),
                    audit: Audit::new("change_member_role", "membership", membership_id),
                    events,
                })
            })
        },
    )
    .await
}

/// workflow's decision on a role-change request, from `approval.decided`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RoleChangeDecision {
    pub approval_id: Uuid,
    pub request_id: Uuid,
    pub approved: bool,
    pub decided_by_user_id: Uuid,
}

/// A pending request, locked.
#[derive(sqlx::FromRow)]
struct PendingRequest {
    kind: String,
    membership_id: Option<Uuid>,
    from_role_code: Option<String>,
    phone_e164: Option<String>,
    to_role_code: String,
    requested_by_user_id: Uuid,
    status: String,
}

async fn lock_request(
    tx: &mut CommandTx<Organization>,
    request_id: Uuid,
) -> Result<Option<PendingRequest>, sqlx::Error> {
    tx.fetch_optional(
        sqlx::query_as(
            "SELECT kind, membership_id, from_role_code, phone_e164, to_role_code, \
                    requested_by_user_id, status \
             FROM organization.role_change_requests WHERE id = $1 FOR UPDATE",
        )
        .bind(request_id),
    )
    .await
}

/// Ends a pending request: `applied`, `rejected` or `lapsed` (with its
/// reason) by a decision, `withdrawn` by its requester, or `expired`.
async fn end_request(
    tx: &mut CommandTx<Organization>,
    request_id: Uuid,
    status: &str,
    approval: Option<Uuid>,
    lapse_reason: Option<&str>,
) -> Result<i32, sqlx::Error> {
    tx.fetch_scalar(
        sqlx::query_scalar(
            "UPDATE organization.role_change_requests SET status = $2, \
             ended_at = clock_timestamp(), approval_ref = $3, lapse_reason = $4, \
             version = version + 1 WHERE id = $1 RETURNING version",
        )
        .bind(request_id)
        .bind(status.to_owned())
        .bind(approval)
        .bind(lapse_reason.map(str::to_owned)),
    )
    .await
}

/// `apply_role_change`: a system command keyed by the `approval.decided`
/// event (TEAM-05). A rejection ends the request `rejected`. An approval is
/// rechecked first and applied only if the requester is still an active
/// Owner and, for a role change, the member still holds the role the
/// request started from (`requester_not_owner`, `member_changed`), or, for
/// an invitation, no invitation to that phone is pending
/// (`invitation_pending`); otherwise the request ends `lapsed` with that
/// reason and nothing else changes. Stored refusals: `request_not_found`
/// (also another organization's), `request_not_pending`, `self_approval`.
/// workflow refuses a decision after seven days, so one that arrives here
/// late was given in time.
pub async fn apply_role_change(
    pool: &PgPool,
    organization_id: OrganizationId,
    event_id: Uuid,
    correlation_id: &str,
    decision: RoleChangeDecision,
) -> Result<Completed, CommandError> {
    let mut canonical = decision.request_id.as_bytes().to_vec();
    canonical.push(u8::from(decision.approved));
    canonical.extend_from_slice(decision.decided_by_user_id.as_bytes());
    let command = SystemCommand::new(
        "apply_role_change",
        event_id,
        Fingerprint::new(1, &canonical),
        correlation_id,
    );
    CommandTx::run_system(
        pool,
        organization_id,
        command,
        move |tx: &mut CommandTx<Organization>| {
            Box::pin(async move {
                let org = tx.organization_id().as_uuid();
                let id = decision.request_id;
                let done = |status: &str| Decision::Commit {
                    result: json!({ "request_id": id, "status": status }),
                    audit: Audit::new("apply_role_change", "role_change_request", id),
                    events: vec![],
                };
                lock_head(tx).await?;
                let Some(request) = lock_request(tx, id).await? else {
                    return Ok(Decision::Refuse {
                        code: "request_not_found",
                    });
                };
                if request.status != "pending" {
                    return Ok(Decision::Refuse {
                        code: "request_not_pending",
                    });
                }
                if decision.decided_by_user_id == request.requested_by_user_id {
                    return Ok(Decision::Refuse {
                        code: "self_approval",
                    });
                }
                let approval = Some(decision.approval_id);
                if !decision.approved {
                    end_request(tx, id, "rejected", approval, None).await?;
                    return Ok(done("rejected"));
                }
                let still_owner: bool = tx
                    .fetch_scalar(
                        sqlx::query_scalar(
                            "SELECT EXISTS (SELECT 1 FROM organization.memberships \
                             WHERE user_id = $1 AND status = 'active' AND role_code = 'owner')",
                        )
                        .bind(request.requested_by_user_id),
                    )
                    .await?;
                let to = stored_role(&request.to_role_code)?;
                let mut reason = (!still_owner).then_some("requester_not_owner");
                if reason.is_none() && request.kind == "invitation" {
                    let phone = request.phone_e164.clone().unwrap_or_default();
                    if pending_invitation(tx, &phone).await? == Some(false) {
                        reason = Some("invitation_pending");
                    } else {
                        insert_invitation(tx, &phone, to, request.requested_by_user_id).await?;
                        end_request(tx, id, "applied", approval, None).await?;
                        return Ok(done("applied"));
                    }
                }
                if reason.is_none() && matches!(request.kind.as_str(), "suspend" | "remove") {
                    let membership_id = request.membership_id.unwrap_or_default();
                    let removing = request.kind == "remove";
                    match lock_target(tx, membership_id).await? {
                        Some((user, current, status))
                            if Some(&current) == request.from_role_code.as_ref()
                                && (status == "active" || (removing && status == "suspended")) =>
                        {
                            // Workflow lets the member approve a demotion of themselves
                            // when two Owners remain; ending is never theirs to approve.
                            if user == decision.decided_by_user_id {
                                reason = Some("subject_approved");
                            } else {
                                let to_status = if removing { "revoked" } else { "suspended" };
                                let why = if removing { "removed" } else { "suspended" };
                                let actor = RoleActor::Approved {
                                    approval: decision.approval_id,
                                };
                                let (payload, head) = set_status(
                                    tx,
                                    membership_id,
                                    user,
                                    &current,
                                    &status,
                                    to_status,
                                    why,
                                    actor,
                                )
                                .await?;
                                end_request(tx, id, "applied", approval, None).await?;
                                let mut applied = done("applied");
                                if let Decision::Commit { events, .. } = &mut applied {
                                    events.push(status_changed(org, head, payload));
                                }
                                return Ok(applied);
                            }
                        }
                        _ => reason = Some("member_changed"),
                    }
                }
                if reason.is_none() {
                    let membership_id = request.membership_id.unwrap_or_default();
                    let target = lock_target(tx, membership_id).await?;
                    match target {
                        Some((user, current, _))
                            if Some(&current) == request.from_role_code.as_ref() =>
                        {
                            let from = stored_role(&current)?;
                            let actor = RoleActor::Approved {
                                approval: decision.approval_id,
                            };
                            let (payload, head) =
                                set_role(tx, membership_id, user, from, to, actor).await?;
                            end_request(tx, id, "applied", approval, None).await?;
                            let mut applied = done("applied");
                            if let Decision::Commit { events, .. } = &mut applied {
                                events.push(role_changed(org, head, payload));
                            }
                            return Ok(applied);
                        }
                        _ => reason = Some("member_changed"),
                    }
                }
                end_request(tx, id, "lapsed", approval, reason).await?;
                Ok(done("lapsed"))
            })
        },
    )
    .await
}

/// What ScanPay staff approved for an Owner (slice S).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OwnerActionApproved {
    pub owner_action_id: Uuid,
    pub owner_user_id: Uuid,
    /// Removed, or else suspended.
    pub remove: bool,
    /// The action's version when it was approved.
    pub version: i64,
}

/// `apply_owner_action`: carries out ScanPay staff's approved suspension or
/// removal of an Owner (shared's `owner_action.approved`; slice S, decided by
/// Mwapsam 27 Dec 2026), keyed by that event. Rechecked under the head's
/// lock: only with exactly two active Owners, so never the last one;
/// otherwise nothing changes and the action lapses (`owner_changed`,
/// `not_two_owners`). Publishes `membership.status_changed` when it does, and
/// always `owner_action.ended`, on which shared closes the action.
pub async fn apply_owner_action(
    pool: &PgPool,
    organization_id: OrganizationId,
    event_id: Uuid,
    correlation_id: &str,
    approved: OwnerActionApproved,
) -> Result<Completed, CommandError> {
    let mut canonical = approved.owner_action_id.as_bytes().to_vec();
    canonical.extend_from_slice(approved.owner_user_id.as_bytes());
    canonical.push(u8::from(approved.remove));
    let command = SystemCommand::new(
        "apply_owner_action",
        event_id,
        Fingerprint::new(1, &canonical),
        correlation_id,
    );
    CommandTx::run_system(
        pool,
        organization_id,
        command,
        move |tx: &mut CommandTx<Organization>| {
            Box::pin(async move {
                let org = tx.organization_id().as_uuid();
                let action = approved.owner_action_id;
                lock_head(tx).await?;
                let owner: Option<(Uuid, String)> = tx
                    .fetch_optional(
                        sqlx::query_as(
                            "SELECT id, role_code FROM organization.memberships \
                             WHERE user_id = $1 AND status = 'active' AND role_code = 'owner' \
                             FOR UPDATE",
                        )
                        .bind(approved.owner_user_id),
                    )
                    .await?;
                let mut events = vec![];
                let lapse_reason = match owner {
                    None => Some("owner_changed"),
                    Some(_) if active_owners(tx).await? != 2 => Some("not_two_owners"),
                    Some((membership, role)) => {
                        let (to, why) = if approved.remove {
                            ("revoked", "removed")
                        } else {
                            ("suspended", "suspended")
                        };
                        let (user, actor) = (
                            approved.owner_user_id,
                            RoleActor::Approved { approval: action },
                        );
                        let (payload, head) =
                            set_status(tx, membership, user, &role, "active", to, why, actor)
                                .await?;
                        events.push(status_changed(org, head, payload));
                        None
                    }
                };
                events.push(Event::new(
                    "owner_action.ended",
                    1,
                    "owner_action",
                    action,
                    approved.version + 1,
                    json!({ "owner_action_id": action, "lapse_reason": lapse_reason }),
                ));
                Ok(Decision::Commit {
                    result: json!({ "owner_action_id": action, "lapse_reason": lapse_reason }),
                    audit: Audit::new("apply_owner_action", "owner_action", action),
                    events,
                })
            })
        },
    )
    .await
}

/// `withdraw_role_change`: its requester withdraws a pending role-change
/// request (permission `team.manage`); sensitive. Stored refusals:
/// `request_not_found` (also another organization's), `not_permitted` (not
/// the requester), `request_not_pending`. Publishes `role_change.withdrawn`,
/// on which workflow supersedes the approval.
pub async fn withdraw_role_change(
    pool: &PgPool,
    signed_in: &SignedIn,
    key: IdempotencyKey,
    correlation_id: &str,
    request_id: Uuid,
) -> Result<Completed, CommandError> {
    let command = Command::new(
        "withdraw_role_change",
        key,
        Fingerprint::new(1, request_id.as_bytes()),
        correlation_id,
    )
    .sensitive()
    .target("role_change_request", request_id);
    let caller = signed_in.user_id();
    CommandTx::run_member(
        pool,
        signed_in,
        "team.manage",
        command,
        move |tx: &mut CommandTx<Organization>| {
            Box::pin(async move {
                lock_head(tx).await?;
                let Some(request) = lock_request(tx, request_id).await? else {
                    return Ok(Decision::Refuse {
                        code: "request_not_found",
                    });
                };
                if request.requested_by_user_id != caller {
                    return Ok(Decision::Refuse {
                        code: "not_permitted",
                    });
                }
                if request.status != "pending" {
                    return Ok(Decision::Refuse {
                        code: "request_not_pending",
                    });
                }
                let version = end_request(tx, request_id, "withdrawn", None, None).await?;
                Ok(Decision::Commit {
                    result: json!({ "request_id": request_id, "status": "withdrawn" }),
                    audit: Audit::new("withdraw_role_change", "role_change_request", request_id),
                    events: vec![request_over("role_change.withdrawn", request_id, version)],
                })
            })
        },
    )
    .await
}

/// A pending role-change request, as the organization lists it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, sqlx::FromRow)]
pub struct RoleChangeRequest {
    pub request_id: Uuid,
    pub kind: String,
    pub membership_id: Option<Uuid>,
    pub from_role_code: Option<String>,
    pub phone_e164: Option<String>,
    pub to_role_code: String,
    pub requested_by_user_id: Uuid,
    pub created_at: String,
    /// Seven days after `created_at`; nobody can approve it from then.
    pub expires_at: String,
}

/// The organization's role-change requests still open, oldest first: pending
/// and made less than seven days ago (permission `team.manage`). At most 500, unpaged.
pub async fn list_role_change_requests(
    pool: &PgPool,
    signed_in: &SignedIn,
) -> Result<Vec<RoleChangeRequest>, CommandError> {
    let mut tx = ReadTx::<Organization>::begin_member(pool, signed_in, Some("team.manage")).await?;
    let rows = tx
        .fetch_all(sqlx::query_as(
            "SELECT id AS request_id, kind, membership_id, from_role_code, phone_e164, \
                to_role_code, requested_by_user_id, \
                to_char(created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"') \
                    AS created_at, \
                to_char((created_at + interval '7 days') AT TIME ZONE 'UTC', \
                        'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"') AS expires_at \
             FROM organization.role_change_requests WHERE status = 'pending' \
                AND created_at > clock_timestamp() - interval '7 days' \
             ORDER BY created_at, id LIMIT 500",
        ))
        .await?;
    tx.finish().await?;
    Ok(rows)
}

/// What `change_member_status` does to a live membership.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusChange {
    /// Active to suspended.
    Suspend,
    /// Suspended to active.
    Reinstate,
    /// Active or suspended to revoked, for good.
    Remove,
}

impl StatusChange {
    fn code(self) -> &'static str {
        match self {
            Self::Suspend => "suspend",
            Self::Reinstate => "reinstate",
            Self::Remove => "remove",
        }
    }
}

/// `change_member_status`: suspend, reinstate or remove a member; the
/// permission for the member's role (`team.manage_staff` for Cashier and
/// Viewer, `team.manage` otherwise); sensitive. Stored refusals:
/// `member_not_found` (no live membership, also another organization's),
/// `own_membership`, `not_permitted`, `member_not_active` (suspend),
/// `member_not_suspended` (reinstate). Publishes `membership.status_changed`.
/// A removed member may be invited again.
pub async fn change_member_status(
    pool: &PgPool,
    signed_in: &SignedIn,
    key: IdempotencyKey,
    correlation_id: &str,
    membership_id: Uuid,
    change: StatusChange,
) -> Result<Completed, CommandError> {
    let mut canonical = membership_id.as_bytes().to_vec();
    canonical.extend_from_slice(change.code().as_bytes());
    let command = Command::new(
        "change_member_status",
        key,
        Fingerprint::new(1, &canonical),
        correlation_id,
    )
    .sensitive()
    .target("membership", membership_id);
    let (caller, session) = (signed_in.user_id(), signed_in.session_id());
    CommandTx::run_member(
        pool,
        signed_in,
        "team.manage_staff",
        command,
        move |tx: &mut CommandTx<Organization>| {
            Box::pin(async move {
                let org = tx.organization_id().as_uuid();
                lock_head(tx).await?;
                let Some((user, role, from)) = lock_target(tx, membership_id).await? else {
                    return Ok(Decision::Refuse {
                        code: "member_not_found",
                    });
                };
                // An Owner may remove themselves (TEAM-05); no one else's own
                // membership is theirs to suspend or remove.
                let owner_removes_self =
                    user == caller && role == "owner" && change == StatusChange::Remove;
                if user == caller && !owner_removes_self {
                    return Ok(Decision::Refuse {
                        code: "own_membership",
                    });
                }
                if !holds(tx, caller, stored_role(&role)?.managed_with()).await? {
                    return Ok(Decision::Refuse {
                        code: "not_permitted",
                    });
                }
                let (to, reason) = match (change, from.as_str()) {
                    (StatusChange::Suspend, "active") => ("suspended", "suspended"),
                    (StatusChange::Suspend, _) => {
                        return Ok(Decision::Refuse {
                            code: "member_not_active",
                        });
                    }
                    (StatusChange::Reinstate, "suspended") => ("active", "reinstated"),
                    (StatusChange::Reinstate, _) => {
                        return Ok(Decision::Refuse {
                            code: "member_not_suspended",
                        });
                    }
                    (StatusChange::Remove, _) => ("revoked", "removed"),
                };
                if role == "owner" && change != StatusChange::Reinstate {
                    let owners = active_owners(tx).await?;
                    match owner_ending_gate(user == caller, from == "active", owners) {
                        OwnerEndingGate::Refuse(code) => return Ok(Decision::Refuse { code }),
                        OwnerEndingGate::StepUp => {
                            if let Some(refusal) = stepped_up(tx).await? {
                                return Ok(refusal);
                            }
                        }
                        OwnerEndingGate::OwnerApproval => {
                            let Some(ended) = make_room(tx, Some(membership_id), None).await?
                            else {
                                return Ok(Decision::Refuse {
                                    code: "role_change_pending",
                                });
                            };
                            if let Some(refusal) = stepped_up(tx).await? {
                                return Ok(refusal);
                            }
                            return open_request(
                                tx,
                                Requested {
                                    kind: change.code(),
                                    membership: Some((membership_id, user, Role::Owner)),
                                    phone: None,
                                    to: Role::Owner,
                                    requester: caller,
                                },
                                ended,
                            )
                            .await;
                        }
                    }
                }
                let actor = RoleActor::Member {
                    user: caller,
                    membership: own_membership(tx, caller).await?,
                    session,
                };
                let (payload, head) =
                    set_status(tx, membership_id, user, &role, &from, to, reason, actor).await?;
                Ok(Decision::Commit {
                    result: json!({ "membership_id": membership_id, "status": to }),
                    audit: Audit::new("change_member_status", "membership", membership_id),
                    events: vec![status_changed(org, head, payload)],
                })
            })
        },
    )
    .await
}

/// A branch id for an audit reason, or `none`.
fn shown(branch: Option<Uuid>) -> String {
    branch.map_or_else(|| "none".to_owned(), |id| id.to_string())
}

/// `set_home_branch` (U6, decided by Mwapsam 23 Dec 2026): set, change or
/// clear (`None`) a live member's home branch; permission `team.manage`
/// (Owner); audited. The home branch is informational: it attributes and
/// filters, and never changes the member's role, status or permissions, so
/// no history row, no event and no access-head bump; the audit record's
/// reason says which branch it went from and to. Stored refusals:
/// `member_not_found` (no live membership, also another organization's),
/// `branch_not_found` (not an active branch of this organization).
pub async fn set_home_branch(
    pool: &PgPool,
    signed_in: &SignedIn,
    key: IdempotencyKey,
    correlation_id: &str,
    membership_id: Uuid,
    branch: Option<Uuid>,
) -> Result<Completed, CommandError> {
    let mut canonical = membership_id.as_bytes().to_vec();
    canonical.extend_from_slice(branch.unwrap_or_default().as_bytes());
    let command = Command::new(
        "set_home_branch",
        key,
        Fingerprint::new(1, &canonical),
        correlation_id,
    )
    .sensitive()
    .target("membership", membership_id);
    let caller = signed_in.user_id();
    CommandTx::run_member(
        pool,
        signed_in,
        "team.manage",
        command,
        move |tx: &mut CommandTx<Organization>| {
            Box::pin(async move {
                let org = tx.organization_id().as_uuid();
                if lock_target(tx, membership_id).await?.is_none() {
                    return Ok(Decision::Refuse {
                        code: "member_not_found",
                    });
                }
                // The row is overwritten or deleted, so the audit record says
                // where the member was and is.
                let was: Option<Uuid> = tx
                    .fetch_optional(
                        sqlx::query_as::<_, (Uuid,)>(
                            "SELECT branch_ref FROM organization.member_home_branches \
                             WHERE membership_id = $1",
                        )
                        .bind(membership_id),
                    )
                    .await?
                    .map(|(branch,)| branch);
                match branch {
                    Some(branch) => {
                        let known = tx
                            .fetch_optional(
                                sqlx::query_as::<_, (Uuid,)>(
                                    "SELECT id FROM shared.branch_v1 \
                                     WHERE id = $1 AND status = 'active'",
                                )
                                .bind(branch),
                            )
                            .await?;
                        if known.is_none() {
                            return Ok(Decision::Refuse {
                                code: "branch_not_found",
                            });
                        }
                        tx.execute(
                            sqlx::query(
                                "INSERT INTO organization.member_home_branches \
                                 (membership_id, organization_id, branch_ref, \
                                  set_by_user_id, set_at) \
                                 VALUES ($1, $2, $3, $4, clock_timestamp()) \
                                 ON CONFLICT (membership_id) DO UPDATE SET \
                                 branch_ref = EXCLUDED.branch_ref, \
                                 set_by_user_id = EXCLUDED.set_by_user_id, \
                                 set_at = EXCLUDED.set_at",
                            )
                            .bind(membership_id)
                            .bind(org)
                            .bind(branch)
                            .bind(caller),
                        )
                        .await?;
                    }
                    None => {
                        tx.execute(
                            sqlx::query(
                                "DELETE FROM organization.member_home_branches \
                                 WHERE membership_id = $1",
                            )
                            .bind(membership_id),
                        )
                        .await?;
                    }
                }
                Ok(Decision::Commit {
                    result: json!({
                        "membership_id": membership_id,
                        "home_branch_id": branch,
                    }),
                    audit: Audit::new("set_home_branch", "membership", membership_id)
                        .reason(format!("from {} to {}", shown(was), shown(branch))),
                    events: vec![],
                })
            })
        },
    )
    .await
}
