//! ScanPay staff invite staff (slice R2b; decided by Mwapsam 27 Dec 2026:
//! invitations only, accepted by the person). Every command here belongs to
//! no organization: it runs through `CommandTx::run_platform` and is audited
//! with no organization. A staff member acts only in the scopes they hold
//! (`shared.holds_staff_scope`); the first grant of each scope comes from
//! the staff-grants runbook.

use scanpay_tx::{
    Audit, Command, CommandError, CommandTx, Completed, Decision, Fingerprint, ReadTx, SignedIn,
    domain::Shared,
};
use scanpay_types::{IdempotencyKey, PhoneE164, new_id};
use serde::Serialize;
use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;

use crate::domain::{
    registration::EndReason,
    staff::{INVITATION_VALID_DAYS, StaffScope},
};

/// Lists hold at most this many rows: ScanPay's staff are a handful.
const LIST_LIMIT: i64 = 200;

const HOLDS_SCOPE: &str = "SELECT shared.holds_staff_scope($1)";
const HOLDS_ANY: &str = "SELECT shared.holds_staff_scope('register_business') \
                         OR shared.holds_staff_scope('manage_owners')";

/// A pending invitation as staff of its scope see it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, sqlx::FromRow)]
pub struct StaffInvitation {
    pub staff_invitation_id: Uuid,
    pub phone_e164: String,
    pub scope: String,
    pub invited_by_user_id: Uuid,
    pub created_at: String,
    pub expires_at: String,
}

/// A pending invitation as the invited person sees it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, sqlx::FromRow)]
pub struct MyStaffInvitation {
    pub staff_invitation_id: Uuid,
    pub scope: String,
    pub expires_at: String,
}

/// An active grant as staff of its scope see it. The phone is the one the
/// grant's invitation went to; none for a grant the runbook wrote.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, sqlx::FromRow)]
pub struct StaffGrant {
    pub staff_grant_id: Uuid,
    pub user_id: Uuid,
    pub scope: String,
    pub granted_at: String,
    pub granted_by_user_id: Option<Uuid>,
    pub phone_e164: Option<String>,
}

/// Whether the caller holds `scope`.
async fn holds(
    pool: &PgPool,
    signed_in: &SignedIn,
    scope: StaffScope,
) -> Result<bool, sqlx::Error> {
    let mut read = ReadTx::<Shared>::begin_user(pool, signed_in).await?;
    let held = read
        .fetch_scalar(sqlx::query_scalar(HOLDS_SCOPE).bind(scope.as_str()))
        .await?;
    read.finish().await?;
    Ok(held)
}

/// `not_permitted` for a caller holding no scope at all, else `not_found`:
/// a record in a scope they don't hold answers as an unknown one.
async fn unseen(
    tx: &mut CommandTx<Shared>,
    not_found: &'static str,
) -> Result<Decision, sqlx::Error> {
    let staff: bool = tx.fetch_scalar(sqlx::query_scalar(HOLDS_ANY)).await?;
    Ok(Decision::Refuse {
        code: if staff { not_found } else { "not_permitted" },
    })
}

/// `invite_staff`: a staff member holding `scope` invites `phone` to it,
/// valid 7 days. `invitation_pending` while one is open for that phone and
/// scope (an expired one is ended `expired` first); `not_permitted` without
/// the scope. The inviter's grant is locked `FOR SHARE`, so a concurrent
/// revocation either waits for this or refuses it.
pub async fn invite_staff(
    pool: &PgPool,
    signed_in: &SignedIn,
    key: IdempotencyKey,
    correlation_id: &str,
    phone: &PhoneE164,
    scope: StaffScope,
) -> Result<Completed, CommandError> {
    if !holds(pool, signed_in, scope).await? {
        return Err(CommandError::Refused("not_permitted"));
    }
    let mut fingerprint = scope.as_str().as_bytes().to_vec();
    fingerprint.push(0);
    fingerprint.extend_from_slice(phone.as_str().as_bytes());
    let command = Command::new(
        "invite_staff",
        key,
        Fingerprint::new(1, &fingerprint),
        correlation_id,
    );
    let staff = signed_in.user_id();
    let phone = phone.as_str().to_owned();
    CommandTx::run_platform(
        pool,
        signed_in,
        command,
        move |tx: &mut CommandTx<Shared>| {
            let phone = phone.clone();
            Box::pin(async move {
                let own: Option<(Uuid,)> = tx
                    .fetch_optional(
                        sqlx::query_as(
                            "SELECT id FROM shared.staff_grants \
                         WHERE user_id = $1 AND scope = $2 AND revoked_at IS NULL FOR SHARE",
                        )
                        .bind(staff)
                        .bind(scope.as_str()),
                    )
                    .await?;
                if own.is_none() {
                    return Ok(Decision::Refuse {
                        code: "not_permitted",
                    });
                }
                tx.execute(
                    sqlx::query(
                        "UPDATE shared.staff_invitations \
                     SET status = 'expired', ended_at = clock_timestamp(), version = version + 1 \
                     WHERE phone_e164 = $1 AND scope = $2 AND status = 'pending' \
                       AND expires_at <= clock_timestamp()",
                    )
                    .bind(&phone)
                    .bind(scope.as_str()),
                )
                .await?;
                let id = new_id();
                let inserted: Option<(String,)> = tx
                    .fetch_optional(
                        sqlx::query_as(
                            "WITH t AS (SELECT clock_timestamp() AS at) \
                         INSERT INTO shared.staff_invitations \
                         (id, phone_e164, scope, status, invited_by_user_id, created_at, \
                          expires_at, version) \
                         SELECT $1, $2, $3, 'pending', $4, at, \
                                at + make_interval(days => $5), 1 FROM t \
                         ON CONFLICT (phone_e164, scope) WHERE status = 'pending' DO NOTHING \
                         RETURNING to_char(expires_at AT TIME ZONE 'UTC', \
                                           'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"')",
                        )
                        .bind(id)
                        .bind(&phone)
                        .bind(scope.as_str())
                        .bind(staff)
                        .bind(INVITATION_VALID_DAYS),
                    )
                    .await?;
                let Some((expires_at,)) = inserted else {
                    return Ok(Decision::Refuse {
                        code: "invitation_pending",
                    });
                };
                Ok(Decision::Commit {
                    result: json!({
                        "staff_invitation_id": id,
                        "scope": scope.as_str(),
                        "expires_at": expires_at,
                    }),
                    audit: Audit::new("invite_staff", "staff_invitation", id),
                    events: vec![],
                })
            })
        },
    )
    .await
}

/// Pending, unexpired invitations in the scopes the caller holds, oldest
/// first; `None` if they hold no scope.
pub async fn staff_invitations(
    pool: &PgPool,
    signed_in: &SignedIn,
) -> Result<Option<Vec<StaffInvitation>>, sqlx::Error> {
    let mut read = ReadTx::<Shared>::begin_user(pool, signed_in).await?;
    let staff: bool = read.fetch_scalar(sqlx::query_scalar(HOLDS_ANY)).await?;
    if !staff {
        read.finish().await?;
        return Ok(None);
    }
    let invitations = read
        .fetch_all(
            sqlx::query_as(
                "SELECT id AS staff_invitation_id, phone_e164, scope, invited_by_user_id, \
                        to_char(created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"') \
                            AS created_at, \
                        to_char(expires_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"') \
                            AS expires_at \
                 FROM shared.staff_invitations \
                 WHERE status = 'pending' AND expires_at > clock_timestamp() \
                   AND shared.holds_staff_scope(scope) \
                 ORDER BY created_at, id LIMIT $1",
            )
            .bind(LIST_LIMIT),
        )
        .await?;
    read.finish().await?;
    Ok(Some(invitations))
}

/// The caller's own pending, unexpired invitations: to their verified phone.
pub async fn my_staff_invitations(
    pool: &PgPool,
    signed_in: &SignedIn,
) -> Result<Vec<MyStaffInvitation>, sqlx::Error> {
    let mut read = ReadTx::<Shared>::begin_user(pool, signed_in).await?;
    let invitations = read
        .fetch_all(
            sqlx::query_as(
                "SELECT id AS staff_invitation_id, scope, \
                        to_char(expires_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"') \
                            AS expires_at \
                 FROM shared.staff_invitations \
                 WHERE status = 'pending' AND expires_at > clock_timestamp() \
                   AND phone_e164 IN (SELECT value_e164 FROM shared.user_identifiers \
                                      WHERE user_id = $1 AND verified_at IS NOT NULL) \
                 ORDER BY created_at, id LIMIT $2",
            )
            .bind(signed_in.user_id())
            .bind(LIST_LIMIT),
        )
        .await?;
    read.finish().await?;
    Ok(invitations)
}

/// `revoke_staff_invitation`: staff holding its scope end a pending
/// invitation. `invitation_not_found` for an unknown one or one in a scope
/// they don't hold; `invitation_not_pending` once it has ended;
/// `not_permitted` for a caller holding no scope. Checked only inside the
/// command, so a retry with the same key always replays its answer.
pub async fn revoke_staff_invitation(
    pool: &PgPool,
    signed_in: &SignedIn,
    key: IdempotencyKey,
    correlation_id: &str,
    invitation: Uuid,
) -> Result<Completed, CommandError> {
    let command = Command::new(
        "revoke_staff_invitation",
        key,
        Fingerprint::new(1, invitation.as_bytes()),
        correlation_id,
    );
    let staff = signed_in.user_id();
    CommandTx::run_platform(
        pool,
        signed_in,
        command,
        move |tx: &mut CommandTx<Shared>| {
            Box::pin(async move {
                let status: Option<(String,)> = tx
                    .fetch_optional(
                        sqlx::query_as(
                            "SELECT status FROM shared.staff_invitations \
                         WHERE id = $1 AND shared.holds_staff_scope(scope) FOR UPDATE",
                        )
                        .bind(invitation),
                    )
                    .await?;
                match status.as_ref().map(|(s,)| s.as_str()) {
                    None => return unseen(tx, "invitation_not_found").await,
                    Some("pending") => {}
                    Some(_) => {
                        return Ok(Decision::Refuse {
                            code: "invitation_not_pending",
                        });
                    }
                }
                tx.execute(
                    sqlx::query(
                        "UPDATE shared.staff_invitations \
                     SET status = 'revoked', ended_at = clock_timestamp(), \
                         ended_by_user_id = $2, version = version + 1 \
                     WHERE id = $1",
                    )
                    .bind(invitation)
                    .bind(staff),
                )
                .await?;
                Ok(Decision::Commit {
                    result: json!({ "staff_invitation_id": invitation, "status": "revoked" }),
                    audit: Audit::new("revoke_staff_invitation", "staff_invitation", invitation),
                    events: vec![],
                })
            })
        },
    )
    .await
}

/// An invitation the caller may accept or replay: pending and unexpired to
/// their own verified phone, or accepted by them.
const INVITATION_FOR_CALLER: &str = "SELECT id FROM shared.staff_invitations \
     WHERE id = $1 \
       AND ((status = 'pending' AND expires_at > clock_timestamp() \
             AND phone_e164 IN (SELECT value_e164 FROM shared.user_identifiers \
                                WHERE user_id = $2 AND verified_at IS NOT NULL)) \
            OR (status = 'accepted' AND ended_by_user_id = $2))";

/// `accept_staff_invitation`: the person whose verified phone an invitation
/// names accepts it and holds its scope from now on. One answer,
/// `invitation_not_found`, for an unknown, someone else's, revoked, expired
/// or already accepted invitation; `already_granted` if they hold the scope.
/// A retry with the same key replays.
pub async fn accept_staff_invitation(
    pool: &PgPool,
    signed_in: &SignedIn,
    key: IdempotencyKey,
    correlation_id: &str,
    invitation: Uuid,
) -> Result<Completed, CommandError> {
    let user = signed_in.user_id();
    let mut read = ReadTx::<Shared>::begin_user(pool, signed_in).await?;
    let found: Option<(Uuid,)> = read
        .fetch_optional(
            sqlx::query_as(INVITATION_FOR_CALLER)
                .bind(invitation)
                .bind(user),
        )
        .await?;
    read.finish().await?;
    if found.is_none() {
        return Err(CommandError::Refused("invitation_not_found"));
    }
    let command = Command::new(
        "accept_staff_invitation",
        key,
        Fingerprint::new(1, invitation.as_bytes()),
        correlation_id,
    );
    CommandTx::run_platform(
        pool,
        signed_in,
        command,
        move |tx: &mut CommandTx<Shared>| {
            Box::pin(async move {
                let pending: Option<(String, Uuid)> = tx
                    .fetch_optional(
                        sqlx::query_as(
                            "SELECT scope, invited_by_user_id FROM shared.staff_invitations \
                         WHERE id = $1 AND status = 'pending' AND expires_at > clock_timestamp() \
                           AND phone_e164 IN (SELECT value_e164 FROM shared.user_identifiers \
                                              WHERE user_id = $2 AND verified_at IS NOT NULL) \
                         FOR UPDATE",
                        )
                        .bind(invitation)
                        .bind(user),
                    )
                    .await?;
                let Some((scope, inviter)) = pending else {
                    return Ok(Decision::Refuse {
                        code: "invitation_not_found",
                    });
                };
                let held: bool = tx
                    .fetch_scalar(sqlx::query_scalar(HOLDS_SCOPE).bind(&scope))
                    .await?;
                if held {
                    return Ok(Decision::Refuse {
                        code: "already_granted",
                    });
                }
                let grant = new_id();
                tx.execute(
                    sqlx::query(
                        "UPDATE shared.staff_invitations \
                     SET status = 'accepted', ended_at = clock_timestamp(), \
                         ended_by_user_id = $2, grant_id = $3, version = version + 1 \
                     WHERE id = $1",
                    )
                    .bind(invitation)
                    .bind(user)
                    .bind(grant),
                )
                .await?;
                tx.execute(
                    sqlx::query(
                        "INSERT INTO shared.staff_grants \
                     (id, user_id, scope, granted_at, granted_by_user_id) \
                     VALUES ($1, $2, $3, clock_timestamp(), $4)",
                    )
                    .bind(grant)
                    .bind(user)
                    .bind(&scope)
                    .bind(inviter),
                )
                .await?;
                Ok(Decision::Commit {
                    result: json!({ "staff_grant_id": grant, "scope": scope }),
                    audit: Audit::new("accept_staff_invitation", "staff_grant", grant),
                    events: vec![],
                })
            })
        },
    )
    .await
}

/// Active grants in the scopes the caller holds, oldest first; `None` if
/// they hold no scope.
pub async fn staff_grants(
    pool: &PgPool,
    signed_in: &SignedIn,
) -> Result<Option<Vec<StaffGrant>>, sqlx::Error> {
    let mut read = ReadTx::<Shared>::begin_user(pool, signed_in).await?;
    let staff: bool = read.fetch_scalar(sqlx::query_scalar(HOLDS_ANY)).await?;
    if !staff {
        read.finish().await?;
        return Ok(None);
    }
    let grants = read
        .fetch_all(
            sqlx::query_as(
                "SELECT g.id AS staff_grant_id, g.user_id, g.scope, \
                        to_char(g.granted_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"') \
                            AS granted_at, \
                        g.granted_by_user_id, i.phone_e164 \
                 FROM shared.staff_grants g \
                 LEFT JOIN shared.staff_invitations i ON i.grant_id = g.id \
                 WHERE g.revoked_at IS NULL AND shared.holds_staff_scope(g.scope) \
                 ORDER BY g.granted_at, g.id LIMIT $1",
            )
            .bind(LIST_LIMIT),
        )
        .await?;
    read.finish().await?;
    Ok(Some(grants))
}

/// `revoke_staff_grant`: staff holding its scope end a grant, with a reason
/// kept in the audit record; their own included. The holder's pending
/// invitations in that scope end with it (first, while the revoker still
/// holds the scope if it is their own). `grant_not_found` for an unknown
/// grant or one in a scope they don't hold; `grant_not_active` once
/// revoked; `not_permitted` for a caller holding no scope. Checked only
/// inside the command, so revoking one's own grant and retrying with the
/// same key replays its answer.
pub async fn revoke_staff_grant(
    pool: &PgPool,
    signed_in: &SignedIn,
    key: IdempotencyKey,
    correlation_id: &str,
    grant: Uuid,
    reason: &EndReason,
) -> Result<Completed, CommandError> {
    let mut fingerprint = grant.as_bytes().to_vec();
    fingerprint.extend_from_slice(reason.as_str().as_bytes());
    let command = Command::new(
        "revoke_staff_grant",
        key,
        Fingerprint::new(1, &fingerprint),
        correlation_id,
    );
    let staff = signed_in.user_id();
    let reason = reason.clone();
    CommandTx::run_platform(
        pool,
        signed_in,
        command,
        move |tx: &mut CommandTx<Shared>| {
            let reason = reason.clone();
            Box::pin(async move {
                let found: Option<(Uuid, String, bool)> = tx
                .fetch_optional(
                    sqlx::query_as(
                        "SELECT user_id, scope, revoked_at IS NOT NULL FROM shared.staff_grants \
                         WHERE id = $1 AND shared.holds_staff_scope(scope) FOR UPDATE",
                    )
                    .bind(grant),
                )
                .await?;
                let Some((holder, scope, revoked)) = found else {
                    return unseen(tx, "grant_not_found").await;
                };
                if revoked {
                    return Ok(Decision::Refuse {
                        code: "grant_not_active",
                    });
                }
                tx.execute(
                    sqlx::query(
                        "UPDATE shared.staff_invitations \
                     SET status = 'revoked', ended_at = clock_timestamp(), \
                         ended_by_user_id = $3, version = version + 1 \
                     WHERE invited_by_user_id = $1 AND scope = $2 AND status = 'pending'",
                    )
                    .bind(holder)
                    .bind(&scope)
                    .bind(staff),
                )
                .await?;
                tx.execute(
                    sqlx::query(
                        "UPDATE shared.staff_grants \
                     SET revoked_at = clock_timestamp(), revoked_by_user_id = $2 WHERE id = $1",
                    )
                    .bind(grant)
                    .bind(staff),
                )
                .await?;
                Ok(Decision::Commit {
                    result: json!({ "staff_grant_id": grant, "status": "revoked" }),
                    audit: Audit::new("revoke_staff_grant", "staff_grant", grant)
                        .reason(reason.as_str().to_owned()),
                    events: vec![],
                })
            })
        },
    )
    .await
}
