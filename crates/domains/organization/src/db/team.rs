//! The team (Organization Draft 0.4 §3, §5.2; DEC-31; decided by Mwapsam
//! 19 Dec 2026): invitations by phone that the invitee accepts, role
//! changes, and suspending, reinstating and removing members. Every change
//! locks the organization's access head first (0.4 §5.0), writes its history
//! row and moves the head by one, and publishes its event; shared ends a
//! member's cashier sessions when a change takes tills away from them.

use scanpay_tx::{
    Audit, Command, CommandError, CommandTx, Completed, Decision, Event, Fingerprint, ReadTx,
    SignedIn, domain::Organization,
};
use scanpay_types::{IdempotencyKey, PhoneE164, new_id};
use serde::Serialize;
use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;

use crate::domain::team::Role;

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

/// `invite_member`: permission `team.manage_staff` for a Cashier or Viewer,
/// `team.manage` otherwise (DEC-31); sensitive. Stored refusals:
/// `approval_required` (an Owner or Finance invitation once the
/// organization has a second member: the second Owner's approval isn't
/// built), `invitation_pending` (one pending invitation per phone; an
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
                let org = tx.organization_id().as_uuid();
                lock_head(tx).await?;
                if role.needs_second_owner() {
                    let live: i64 = tx
                        .fetch_scalar(sqlx::query_scalar(
                            "SELECT count(*) FROM organization.memberships \
                             WHERE status IN ('active', 'suspended')",
                        ))
                        .await?;
                    if live > 1 {
                        return Ok(Decision::Refuse {
                            code: "approval_required",
                        });
                    }
                }
                let pending: Option<(Uuid, bool)> = tx
                    .fetch_optional(
                        sqlx::query_as(
                            "SELECT id, expires_at <= clock_timestamp() \
                             FROM organization.invitations \
                             WHERE organization_id = $1 AND phone_e164 = $2 \
                               AND status = 'pending' FOR UPDATE",
                        )
                        .bind(org)
                        .bind(&phone),
                    )
                    .await?;
                match pending {
                    Some((_, false)) => {
                        return Ok(Decision::Refuse {
                            code: "invitation_pending",
                        });
                    }
                    Some((expired, true)) => {
                        tx.execute(
                            sqlx::query(
                                "UPDATE organization.invitations SET status = 'expired', \
                                 ended_at = clock_timestamp(), version = version + 1 \
                                 WHERE id = $1",
                            )
                            .bind(expired),
                        )
                        .await?;
                    }
                    None => {}
                }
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
                        .bind(&phone)
                        .bind(role.code())
                        .bind(inviter)
                        .bind(INVITATION_DAYS),
                    )
                    .await?;
                Ok(Decision::Commit {
                    result: json!({
                        "invitation_id": id,
                        "role_code": role.code(),
                        "expires_at": expires_at,
                    }),
                    audit: Audit::new("invite_member", "invitation", id),
                    events: vec![],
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
    pub role_code: String,
    pub status: String,
    pub founding: bool,
    pub joined_at: String,
    pub phone_e164: Option<String>,
}

/// The organization's live (active and suspended) members, oldest first
/// (permission `team.manage_staff`). At most 500, unpaged.
pub async fn list_members(
    pool: &PgPool,
    signed_in: &SignedIn,
) -> Result<Vec<Member>, CommandError> {
    let mut tx =
        ReadTx::<Organization>::begin_member(pool, signed_in, Some("team.manage_staff")).await?;
    let rows = tx
        .fetch_all(sqlx::query_as(
            "SELECT m.id AS membership_id, m.user_id, m.role_code, m.status, m.founding, \
                    to_char(m.joined_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"') \
                        AS joined_at, \
                    i.phone_e164 \
             FROM organization.memberships m \
             LEFT JOIN organization.invitations i \
                    ON i.membership_id = m.id AND i.organization_id = m.organization_id \
             WHERE m.status IN ('active', 'suspended') \
             ORDER BY m.joined_at, m.id LIMIT 500",
        ))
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

/// `change_member_role`: permission `team.manage_staff` when both roles are
/// Cashier or Viewer, `team.manage` otherwise; sensitive. Stored refusals:
/// `member_not_found` (no live membership, also another organization's),
/// `own_membership`, `not_permitted`, `approval_required` (to Owner or
/// Finance), `role_unchanged`. Publishes `membership.role_changed`. The last
/// active Owner is kept by the commit-time check.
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
                if role.needs_second_owner() {
                    return Ok(Decision::Refuse {
                        code: "approval_required",
                    });
                }
                if role == from_role {
                    return Ok(Decision::Refuse {
                        code: "role_unchanged",
                    });
                }
                let actor = own_membership(tx, caller).await?;
                let version: i32 = tx
                    .fetch_scalar(
                        sqlx::query_scalar(
                            "UPDATE organization.memberships SET version = version + 1, \
                             role_code = $2 WHERE id = $1 RETURNING version",
                        )
                        .bind(membership_id)
                        .bind(role.code()),
                    )
                    .await?;
                tx.execute(
                    sqlx::query(
                        "INSERT INTO organization.membership_transitions \
                         (id, organization_id, membership_id, membership_version, \
                          transition_type, from_role_code, to_role_code, reason_code, \
                          actor_kind, actor_user_id, actor_membership_id, session_ref, \
                          occurred_at) \
                         VALUES ($1, $2, $3, $4, 'role_changed', $5, $6, 'role_changed', \
                                 'member', $7, $8, $9, clock_timestamp())",
                    )
                    .bind(new_id())
                    .bind(org)
                    .bind(membership_id)
                    .bind(version)
                    .bind(&from)
                    .bind(role.code())
                    .bind(caller)
                    .bind(actor)
                    .bind(session),
                )
                .await?;
                let head = bump_head(tx).await?;
                Ok(Decision::Commit {
                    result: json!({ "membership_id": membership_id, "role_code": role.code() }),
                    audit: Audit::new("change_member_role", "membership", membership_id),
                    events: vec![Event::new(
                        "membership.role_changed",
                        1,
                        "org_access",
                        org,
                        head,
                        json!({
                            "membership_id": membership_id,
                            "user_id": user,
                            "from_role_code": from,
                            "to_role_code": role.code(),
                        }),
                    )],
                })
            })
        },
    )
    .await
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
                if user == caller {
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
                let actor = own_membership(tx, caller).await?;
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
                tx.execute(
                    sqlx::query(
                        "INSERT INTO organization.membership_transitions \
                         (id, organization_id, membership_id, membership_version, \
                          transition_type, from_status, to_status, reason_code, actor_kind, \
                          actor_user_id, actor_membership_id, session_ref, occurred_at) \
                         VALUES ($1, $2, $3, $4, 'status_changed', $5, $6, $7, 'member', \
                                 $8, $9, $10, clock_timestamp())",
                    )
                    .bind(new_id())
                    .bind(org)
                    .bind(membership_id)
                    .bind(version)
                    .bind(&from)
                    .bind(to)
                    .bind(reason)
                    .bind(caller)
                    .bind(actor)
                    .bind(session),
                )
                .await?;
                let head = bump_head(tx).await?;
                Ok(Decision::Commit {
                    result: json!({ "membership_id": membership_id, "status": to }),
                    audit: Audit::new("change_member_status", "membership", membership_id),
                    events: vec![Event::new(
                        "membership.status_changed",
                        1,
                        "org_access",
                        org,
                        head,
                        json!({
                            "membership_id": membership_id,
                            "user_id": user,
                            "role_code": role,
                            "from_status": from,
                            "to_status": to,
                        }),
                    )],
                })
            })
        },
    )
    .await
}
