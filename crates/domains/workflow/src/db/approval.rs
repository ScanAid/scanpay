//! Approval requests (Workflow Draft 0.3, brought forward to Phase 1 for
//! cash-up variances and to Phase 2 for cash refunds; decided by Mwapsam
//! 19 Dec 2026). An approval authorizes one exact thing once and never moves
//! money (R4): a `till_variance` request names a till session and the one
//! count it approves; a `cash_refund` request names one refund. retail
//! rechecks and acts when it consumes `approval.decided`. DEC-37 stays at
//! its safe default: every variance and every refund is approved.

use scanpay_tx::{
    Audit, Cashier, Command, CommandError, CommandTx, Completed, Decision, Event, Fingerprint,
    ReadTx, SignedIn, SystemCommand, Terminal, domain::Workflow,
};
use scanpay_types::{IdempotencyKey, OrganizationId, new_id};
use serde::Serialize;
use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;

use crate::domain::Reason;

/// Approving or rejecting a cash-up variance or a cash refund (DEC-31:
/// Owner, Manager).
const APPROVE: &str = "cash.approve";

/// Deciding a role-change request (TEAM-05: Owner only).
const TEAM_APPROVE: &str = "team.approve";

/// A held variance, as retail's `till_session.variance_held` v1 carries it.
#[derive(Debug, Clone)]
pub struct HeldVariance {
    pub till_session_id: Uuid,
    pub count_id: Uuid,
    pub currency: String,
    pub variance_minor: i64,
    pub counted_by_user_id: Uuid,
    /// The count closed a till whose device is gone (slice 2c), so approving
    /// it on one's own phone takes a step-up, as the count did.
    pub till_disconnected: bool,
}

/// `request_variance_approval`: a system command keyed by the
/// `till_session.variance_held` event's id. Supersedes the session's pending
/// request, if any (a newer count replaces it), and opens one for this count.
pub async fn request_variance_approval(
    pool: &PgPool,
    organization_id: OrganizationId,
    event_id: Uuid,
    correlation_id: &str,
    held: HeldVariance,
) -> Result<Completed, CommandError> {
    let mut canonical = held.till_session_id.as_bytes().to_vec();
    canonical.extend_from_slice(held.count_id.as_bytes());
    canonical.extend_from_slice(held.currency.as_bytes());
    canonical.extend_from_slice(&held.variance_minor.to_be_bytes());
    canonical.extend_from_slice(held.counted_by_user_id.as_bytes());
    if held.till_disconnected {
        canonical.extend_from_slice(b"till_disconnected");
    }
    let command = SystemCommand::new(
        "request_variance_approval",
        event_id,
        Fingerprint::new(1, &canonical),
        correlation_id,
    );
    CommandTx::run_system(
        pool,
        organization_id,
        command,
        move |tx: &mut CommandTx<Workflow>| {
            let held = held.clone();
            Box::pin(async move {
                let org = tx.organization_id().as_uuid();
                tx.execute(
                    sqlx::query(
                        "UPDATE workflow.approval_requests SET status = 'superseded', \
                         decided_at = clock_timestamp(), version = version + 1 \
                         WHERE organization_id = $1 AND kind = 'till_variance' \
                           AND subject_id = $2 AND status = 'pending'",
                    )
                    .bind(org)
                    .bind(held.till_session_id),
                )
                .await?;
                let id = new_id();
                tx.execute(
                    sqlx::query(
                        "INSERT INTO workflow.approval_requests \
                         (id, organization_id, kind, subject_id, subject_ref, currency, \
                          amount_minor, requested_by_user_id, needs_step_up, status, \
                          created_at, version) \
                         VALUES ($1, $2, 'till_variance', $3, $4, $5, $6, $7, $8, 'pending', \
                                 clock_timestamp(), 1)",
                    )
                    .bind(id)
                    .bind(org)
                    .bind(held.till_session_id)
                    .bind(held.count_id)
                    .bind(&held.currency)
                    .bind(held.variance_minor)
                    .bind(held.counted_by_user_id)
                    .bind(held.till_disconnected),
                )
                .await?;
                Ok(Decision::Commit {
                    result: json!({ "approval_id": id, "status": "pending" }),
                    audit: Audit::new("request_approval", "approval_request", id),
                    events: vec![],
                })
            })
        },
    )
    .await
}

/// `supersede_variance_approval`: a system command keyed by retail's
/// `till_session.variance_cleared` event id. A later count of the session
/// matched and closed it, so its pending request ends `superseded` and can
/// no longer be approved (approving it would close nothing). Stored refusal
/// `no_pending_request` when the session has none (it was decided first, or
/// never held).
pub async fn supersede_variance_approval(
    pool: &PgPool,
    organization_id: OrganizationId,
    event_id: Uuid,
    correlation_id: &str,
    till_session_id: Uuid,
    count_id: Uuid,
) -> Result<Completed, CommandError> {
    let mut canonical = till_session_id.as_bytes().to_vec();
    canonical.extend_from_slice(count_id.as_bytes());
    let command = SystemCommand::new(
        "supersede_variance_approval",
        event_id,
        Fingerprint::new(1, &canonical),
        correlation_id,
    );
    CommandTx::run_system(
        pool,
        organization_id,
        command,
        move |tx: &mut CommandTx<Workflow>| {
            Box::pin(async move {
                let org = tx.organization_id().as_uuid();
                let ended: Option<(Uuid,)> = tx
                    .fetch_optional(
                        sqlx::query_as(
                            "UPDATE workflow.approval_requests SET status = 'superseded', \
                             decided_at = clock_timestamp(), version = version + 1 \
                             WHERE organization_id = $1 AND kind = 'till_variance' \
                               AND subject_id = $2 AND status = 'pending' \
                             RETURNING id",
                        )
                        .bind(org)
                        .bind(till_session_id),
                    )
                    .await?;
                let Some((id,)) = ended else {
                    return Ok(Decision::Refuse {
                        code: "no_pending_request",
                    });
                };
                Ok(Decision::Commit {
                    result: json!({ "approval_id": id, "status": "superseded" }),
                    audit: Audit::new("supersede_approval", "approval_request", id),
                    events: vec![],
                })
            })
        },
    )
    .await
}

/// A refund asked for, as retail's `cash_refund.requested` v1 carries it.
#[derive(Debug, Clone)]
pub struct RequestedRefund {
    pub refund_id: Uuid,
    pub currency: String,
    pub amount_minor: i64,
    pub requested_by_user_id: Uuid,
}

/// `request_refund_approval`: a system command keyed by the
/// `cash_refund.requested` event's id. Opens one pending `cash_refund`
/// request for the refund (POS-15; DEC-37's safe default: every refund is
/// approved).
pub async fn request_refund_approval(
    pool: &PgPool,
    organization_id: OrganizationId,
    event_id: Uuid,
    correlation_id: &str,
    refund: RequestedRefund,
) -> Result<Completed, CommandError> {
    open_refund_approval(
        pool,
        organization_id,
        event_id,
        correlation_id,
        refund,
        RefundKind::Cash,
    )
    .await
}

/// `request_ticket_refund_approval`: a system command keyed by the
/// `ticket_refund.requested` event's id. Opens one pending `ticket_refund`
/// request for a Transit ticket's refund (V2, decided by Mwapsam 27 Dec
/// 2026), decided as a cash refund is.
pub async fn request_ticket_refund_approval(
    pool: &PgPool,
    organization_id: OrganizationId,
    event_id: Uuid,
    correlation_id: &str,
    refund: RequestedRefund,
) -> Result<Completed, CommandError> {
    open_refund_approval(
        pool,
        organization_id,
        event_id,
        correlation_id,
        refund,
        RefundKind::Ticket,
    )
    .await
}

/// `request_bill_refund_approval`: a system command keyed by the
/// `bill_refund.requested` event's id. Opens one pending `bill_refund`
/// request for a Restaurant bill's refund (V5), decided as a cash refund is.
pub async fn request_bill_refund_approval(
    pool: &PgPool,
    organization_id: OrganizationId,
    event_id: Uuid,
    correlation_id: &str,
    refund: RequestedRefund,
) -> Result<Completed, CommandError> {
    open_refund_approval(
        pool,
        organization_id,
        event_id,
        correlation_id,
        refund,
        RefundKind::Bill,
    )
    .await
}

/// Which refund an approval request is for.
#[derive(Debug, Clone, Copy)]
enum RefundKind {
    Cash,
    Ticket,
    Bill,
}

impl RefundKind {
    fn kind(self) -> &'static str {
        match self {
            Self::Cash => "cash_refund",
            Self::Ticket => "ticket_refund",
            Self::Bill => "bill_refund",
        }
    }

    fn command(self) -> &'static str {
        match self {
            Self::Cash => "request_refund_approval",
            Self::Ticket => "request_ticket_refund_approval",
            Self::Bill => "request_bill_refund_approval",
        }
    }
}

async fn open_refund_approval(
    pool: &PgPool,
    organization_id: OrganizationId,
    event_id: Uuid,
    correlation_id: &str,
    refund: RequestedRefund,
    kind: RefundKind,
) -> Result<Completed, CommandError> {
    let mut canonical = refund.refund_id.as_bytes().to_vec();
    canonical.extend_from_slice(refund.currency.as_bytes());
    canonical.extend_from_slice(&refund.amount_minor.to_be_bytes());
    canonical.extend_from_slice(refund.requested_by_user_id.as_bytes());
    let command = SystemCommand::new(
        kind.command(),
        event_id,
        Fingerprint::new(1, &canonical),
        correlation_id,
    );
    CommandTx::run_system(
        pool,
        organization_id,
        command,
        move |tx: &mut CommandTx<Workflow>| {
            let refund = refund.clone();
            Box::pin(async move {
                let id = new_id();
                tx.execute(
                    sqlx::query(
                        "INSERT INTO workflow.approval_requests \
                         (id, organization_id, kind, subject_id, subject_ref, currency, \
                          amount_minor, requested_by_user_id, status, created_at, version) \
                         VALUES ($1, $2, $7, $3, $3, $4, $5, $6, 'pending', \
                                 clock_timestamp(), 1)",
                    )
                    .bind(id)
                    .bind(tx.organization_id().as_uuid())
                    .bind(refund.refund_id)
                    .bind(&refund.currency)
                    .bind(refund.amount_minor)
                    .bind(refund.requested_by_user_id)
                    .bind(kind.kind()),
                )
                .await?;
                Ok(Decision::Commit {
                    result: json!({ "approval_id": id, "status": "pending" }),
                    audit: Audit::new("request_approval", "approval_request", id),
                    events: vec![],
                })
            })
        },
    )
    .await
}

/// A role change asked for, as organization's `role_change.requested` v1
/// carries it. `subject_user_id` is the member it changes (none for an
/// invitation).
#[derive(Debug, Clone)]
pub struct RequestedRoleChange {
    pub request_id: Uuid,
    pub requested_by_user_id: Uuid,
    pub subject_user_id: Option<Uuid>,
    /// The request suspends or removes its subject: the subject never decides
    /// it, whatever the number of Owners.
    pub ends_membership: bool,
    /// When organization recorded it, from which its seven days count; an
    /// event from before 2 Jan 2027 doesn't say, and counts from now.
    pub requested_at: Option<String>,
}

/// `request_role_change_approval`: a system command keyed by the
/// `role_change.requested` event's id. Opens one pending
/// `member_role_change` request, with no amount, for an independent Owner
/// (TEAM-05).
pub async fn request_role_change_approval(
    pool: &PgPool,
    organization_id: OrganizationId,
    event_id: Uuid,
    correlation_id: &str,
    requested: RequestedRoleChange,
) -> Result<Completed, CommandError> {
    let mut canonical = requested.request_id.as_bytes().to_vec();
    canonical.extend_from_slice(requested.requested_by_user_id.as_bytes());
    if let Some(subject) = requested.subject_user_id {
        canonical.extend_from_slice(subject.as_bytes());
    }
    let command = SystemCommand::new(
        "request_role_change_approval",
        event_id,
        Fingerprint::new(1, &canonical),
        correlation_id,
    );
    CommandTx::run_system(
        pool,
        organization_id,
        command,
        move |tx: &mut CommandTx<Workflow>| {
            let requested_at = requested.requested_at.clone();
            Box::pin(async move {
                let id = new_id();
                tx.execute(
                    sqlx::query(
                        "INSERT INTO workflow.approval_requests \
                         (id, organization_id, kind, subject_id, subject_ref, \
                          subject_user_id, ends_membership, requested_by_user_id, status, \
                          created_at, version) \
                         VALUES ($1, $2, 'member_role_change', $3, $3, $4, $6, $5, 'pending', \
                                 coalesce($7::timestamptz, clock_timestamp()), 1)",
                    )
                    .bind(id)
                    .bind(tx.organization_id().as_uuid())
                    .bind(requested.request_id)
                    .bind(requested.subject_user_id)
                    .bind(requested.requested_by_user_id)
                    .bind(requested.ends_membership)
                    .bind(requested_at),
                )
                .await?;
                Ok(Decision::Commit {
                    result: json!({ "approval_id": id, "status": "pending" }),
                    audit: Audit::new("request_approval", "approval_request", id),
                    events: vec![],
                })
            })
        },
    )
    .await
}

/// `supersede_role_change_approval`: a system command keyed by
/// organization's `role_change.withdrawn` or `role_change.expired` event id. The request's pending
/// approval ends `superseded`. Stored refusal `no_pending_request` when it
/// has none (it was decided first).
pub async fn supersede_role_change_approval(
    pool: &PgPool,
    organization_id: OrganizationId,
    event_id: Uuid,
    correlation_id: &str,
    request_id: Uuid,
) -> Result<Completed, CommandError> {
    let command = SystemCommand::new(
        "supersede_role_change_approval",
        event_id,
        Fingerprint::new(1, request_id.as_bytes()),
        correlation_id,
    );
    CommandTx::run_system(
        pool,
        organization_id,
        command,
        move |tx: &mut CommandTx<Workflow>| {
            Box::pin(async move {
                let org = tx.organization_id().as_uuid();
                let ended: Option<(Uuid,)> = tx
                    .fetch_optional(
                        sqlx::query_as(
                            "UPDATE workflow.approval_requests SET status = 'superseded', \
                             decided_at = clock_timestamp(), version = version + 1 \
                             WHERE organization_id = $1 AND kind = 'member_role_change' \
                               AND subject_id = $2 AND status = 'pending' \
                             RETURNING id",
                        )
                        .bind(org)
                        .bind(request_id),
                    )
                    .await?;
                let Some((id,)) = ended else {
                    return Ok(Decision::Refuse {
                        code: "no_pending_request",
                    });
                };
                Ok(Decision::Commit {
                    result: json!({ "approval_id": id, "status": "superseded" }),
                    audit: Audit::new("supersede_approval", "approval_request", id),
                    events: vec![],
                })
            })
        },
    )
    .await
}

/// A pending approval request, as `GET /v1/approvals` lists it. A
/// `member_role_change` request has no amount.
#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct Approval {
    pub approval_id: Uuid,
    pub kind: String,
    pub subject_id: Uuid,
    pub subject_ref: Uuid,
    pub currency: Option<String>,
    pub amount_minor: Option<i64>,
    pub requested_by_user_id: Uuid,
    pub created_at: String,
    /// `pending`, in every list and view: not part of the answer.
    #[serde(skip)]
    pub status: String,
}

/// The organization's pending requests, newest first, at most 500.
/// Permission `cash.approve`; `member_role_change` requests only for a
/// caller who also holds `team.approve`, and only for seven days.
pub async fn list_approvals(
    pool: &PgPool,
    signed_in: &SignedIn,
) -> Result<Vec<Approval>, CommandError> {
    let mut tx = ReadTx::<Workflow>::begin_member(pool, signed_in, Some(APPROVE)).await?;
    let pending = tx
        .fetch_all(
            sqlx::query_as(
            "SELECT id AS approval_id, kind, subject_id, subject_ref, currency::text AS currency, \
                    amount_minor, requested_by_user_id, \
                    to_char(created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"') \
                        AS created_at, status \
             FROM workflow.approval_requests WHERE status = 'pending' \
               AND (kind <> 'member_role_change' OR \
                    created_at > clock_timestamp() - interval '7 days' AND EXISTS ( \
                   SELECT 1 FROM organization.member_permissions_v1 \
                   WHERE user_id = $1 AND permission_code = 'team.approve' \
                     AND membership_status = 'active')) \
             ORDER BY created_at DESC, id LIMIT 500",
            )
            .bind(signed_in.user_id()),
        )
        .await?;
    tx.finish().await?;
    Ok(pending)
}

/// Cash a business's only active member approved alone.
#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct SelfApproval {
    pub approval_id: Uuid,
    pub kind: String,
    pub subject_id: Uuid,
    pub subject_ref: Uuid,
    pub currency: String,
    pub amount_minor: i64,
    pub approved_by_user_id: Uuid,
    pub created_at: String,
    pub approved_at: String,
    pub reason: String,
}

/// One page of the cash refunds and till differences that the member who
/// asked for them also approved, newest first, and the cursor of the next.
/// [`decide`] allows that only to an organization's only active member, so
/// who asked and who decided being one person is the record of it. Permission
/// `cash.approve`, whose holders see these requests while they wait
/// (Proposed).
pub async fn list_self_approved(
    pool: &PgPool,
    signed_in: &SignedIn,
    after: Option<Uuid>,
    limit: u16,
) -> Result<(Vec<SelfApproval>, Option<Uuid>), CommandError> {
    let mut tx = ReadTx::<Workflow>::begin_member(pool, signed_in, Some(APPROVE)).await?;
    let mut found: Vec<SelfApproval> = tx
        .fetch_all(
            sqlx::query_as(
                "SELECT id AS approval_id, kind, subject_id, subject_ref, \
                        currency::text AS currency, amount_minor, \
                        decided_by_user_id AS approved_by_user_id, \
                        to_char(created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"') \
                            AS created_at, \
                        to_char(decided_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"') \
                            AS approved_at, reason \
                 FROM workflow.approval_requests \
                 WHERE status = 'approved' AND kind <> 'member_role_change' \
                   AND decided_by_user_id = requested_by_user_id \
                   AND ($1::uuid IS NULL OR id < $1) \
                 ORDER BY id DESC LIMIT $2",
            )
            .bind(after)
            .bind(i64::from(limit) + 1),
        )
        .await?;
    tx.finish().await?;
    let more = found.len() > usize::from(limit);
    found.truncate(usize::from(limit));
    let next = found.last().filter(|_| more).map(|a| a.approval_id);
    Ok((found, next))
}

/// The pending request for `subject_id` (a till session's variance, a cash
/// refund, a Restaurant bill's refund), read at a till by its signed-in cashier (`till.operate`), so a
/// manager's PIN can decide it there. Knowing the subject is what lets the
/// till find it; nothing else is listed there. At most one per kind. A cash
/// difference has no amount here unless the signed-in member holds
/// `cash.approve`: a cashier who knew it could count again to match (Mwapsam,
/// 1 Jan 2027).
pub async fn list_approvals_at_till(
    pool: &PgPool,
    cashier: &Cashier,
    subject_id: Uuid,
) -> Result<Vec<Approval>, CommandError> {
    let mut tx = ReadTx::<Workflow>::begin_pos(pool, cashier, Some("till.operate")).await?;
    let pending = tx
        .fetch_all(
            sqlx::query_as(
                "SELECT id AS approval_id, kind, subject_id, subject_ref, currency::text AS currency, \
                        CASE WHEN kind <> 'till_variance' OR EXISTS ( \
                            SELECT 1 FROM organization.member_permissions_v1 \
                            WHERE user_id = $2 AND permission_code = 'cash.approve' \
                              AND membership_status = 'active') THEN amount_minor END \
                            AS amount_minor, \
                        requested_by_user_id, \
                        to_char(created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"') \
                            AS created_at, status \
                 FROM workflow.approval_requests \
                 WHERE status = 'pending' AND subject_id = $1 \
                   AND kind IN ('till_variance', 'cash_refund', 'bill_refund') \
                 ORDER BY created_at DESC, id",
            )
            .bind(subject_id)
            .bind(cashier.user_id()),
        )
        .await?;
    tx.finish().await?;
    Ok(pending)
}

/// What the member whose PIN was checked at a till would decide there: one
/// pending request a till can find ([`list_approvals_at_till`]), with the
/// amount that list leaves out, so nobody approves a cash difference unseen
/// (Mwapsam, review of 1 Jan 2027). Permission `cash.approve`. Refused
/// `approval_not_found` (also another organization's, and a request a till
/// never lists) or `approval_not_pending`.
pub async fn view_approval_at_till(
    pool: &PgPool,
    at_till: &Terminal,
    approval_id: Uuid,
) -> Result<Approval, CommandError> {
    let mut tx = ReadTx::<Workflow>::begin_terminal(pool, at_till, APPROVE).await?;
    let found: Option<Approval> = tx
        .fetch_optional(
            sqlx::query_as(
                "SELECT id AS approval_id, kind, subject_id, subject_ref, \
                        currency::text AS currency, amount_minor, requested_by_user_id, \
                        to_char(created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"') \
                            AS created_at, status \
                 FROM workflow.approval_requests \
                 WHERE id = $1 AND kind IN ('till_variance', 'cash_refund', 'bill_refund')",
            )
            .bind(approval_id),
        )
        .await?;
    tx.finish().await?;
    match found {
        None => Err(CommandError::Refused("approval_not_found")),
        Some(found) if found.status != "pending" => {
            Err(CommandError::Refused("approval_not_pending"))
        }
        Some(found) => Ok(found),
    }
}

/// A request as `decide_approval` locks it: status, kind, subject id and
/// ref, requester, subject user, whether it ends a membership, whether it
/// needs a step-up, version, and whether it is a role change made seven days
/// ago or more.
type Pending = (
    String,
    String,
    Uuid,
    Uuid,
    Uuid,
    Option<Uuid>,
    bool,
    bool,
    i32,
    bool,
);

/// What an approver decides.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Approve,
    Reject,
}

impl Verdict {
    fn status(self) -> &'static str {
        match self {
            Self::Approve => "approved",
            Self::Reject => "rejected",
        }
    }

    fn command(self) -> &'static str {
        match self {
            Self::Approve => "approve_request",
            Self::Reject => "reject_request",
        }
    }
}

/// `approve_request` / `reject_request`: permission `cash.approve`,
/// sensitive, with a reason. Stored refusals: `approval_not_found` (also
/// another organization's), `approval_not_pending`, `approval_expired` (a
/// role change, after seven days), `self_approval` (the
/// requester decides their own request, R7; a role change's own member too,
/// unless there are exactly two Owners; for a variance or a cash refund, an
/// organization with exactly one active member decides its own, audited as
/// self-approved, Mwapsam 27 Dec 2026). Publishes `approval.decided`; the decision moves no money
/// (R4).
pub async fn decide_approval(
    pool: &PgPool,
    signed_in: &SignedIn,
    key: IdempotencyKey,
    correlation_id: &str,
    approval_id: Uuid,
    verdict: Verdict,
    reason: &Reason,
) -> Result<Completed, CommandError> {
    let mut canonical = approval_id.as_bytes().to_vec();
    canonical.extend_from_slice(reason.as_str().as_bytes());
    let command = Command::new(
        "decide_approval",
        key,
        Fingerprint::new(
            1,
            &[verdict.command().as_bytes(), b"\n", &canonical].concat(),
        ),
        correlation_id,
    )
    .sensitive()
    .target("approval_request", approval_id);
    let reason = reason.as_str().to_owned();
    CommandTx::run_member(
        pool,
        signed_in,
        APPROVE,
        command,
        move |tx: &mut CommandTx<Workflow>| {
            Box::pin(decide(tx, approval_id, verdict, reason.clone(), false))
        },
    )
    .await
}

/// `decide_approval` at a till (slice 2; ADR-018): the member whose PIN
/// shared checked at the till where a cashier is signed in decides the
/// request exactly as with their own token, while that cashier session is
/// live; audited with the till's cashier session and device. A role change
/// still needs the member's own device step-up, so at a till its approval
/// is `step_up_required`.
pub async fn decide_approval_at_till(
    pool: &PgPool,
    at_till: &Terminal,
    key: IdempotencyKey,
    correlation_id: &str,
    approval_id: Uuid,
    verdict: Verdict,
    reason: &Reason,
) -> Result<Completed, CommandError> {
    let mut canonical = approval_id.as_bytes().to_vec();
    canonical.extend_from_slice(reason.as_str().as_bytes());
    canonical.extend_from_slice(at_till.user_id().as_bytes());
    let command = Command::new(
        "decide_approval",
        key,
        Fingerprint::new(
            1,
            &[verdict.command().as_bytes(), b"\n", &canonical].concat(),
        ),
        correlation_id,
    )
    .sensitive()
    .target("approval_request", approval_id);
    let reason = reason.as_str().to_owned();
    CommandTx::run_terminal(
        pool,
        at_till,
        APPROVE,
        command,
        move |tx: &mut CommandTx<Workflow>| {
            Box::pin(decide(tx, approval_id, verdict, reason.clone(), true))
        },
    )
    .await
}

/// The decision itself, for the member the command runs for. A request that
/// needs a step-up takes one to approve, unless their PIN was just checked
/// `at_till`.
async fn decide(
    tx: &mut CommandTx<Workflow>,
    approval_id: Uuid,
    verdict: Verdict,
    reason: String,
    at_till: bool,
) -> Result<Decision, sqlx::Error> {
    let approver = tx
        .user_id()
        .ok_or_else(|| sqlx::Error::Protocol("an approval is decided by a member".into()))?;
    let request: Option<Pending> = tx
        .fetch_optional(
            sqlx::query_as(
                "SELECT status, kind, subject_id, subject_ref, requested_by_user_id, \
                        subject_user_id, ends_membership, needs_step_up, version, \
                        kind = 'member_role_change' \
                            AND created_at <= clock_timestamp() - interval '7 days' \
                 FROM workflow.approval_requests WHERE id = $1 FOR UPDATE",
            )
            .bind(approval_id),
        )
        .await?;
    let Some((
        status,
        kind,
        subject_id,
        subject_ref,
        requester,
        subject_user,
        ends_membership,
        needs_step_up,
        version,
        expired,
    )) = request
    else {
        return Ok(Decision::Refuse {
            code: "approval_not_found",
        });
    };
    if status != "pending" {
        return Ok(Decision::Refuse {
            code: "approval_not_pending",
        });
    }
    if kind == "member_role_change" {
        let owner: bool = tx
            .fetch_scalar(
                sqlx::query_scalar(
                    "SELECT EXISTS (SELECT 1 FROM organization.member_permissions_v1 \
                     WHERE user_id = $1 AND permission_code = $2 \
                       AND membership_status = 'active')",
                )
                .bind(approver)
                .bind(TEAM_APPROVE),
            )
            .await?;
        if !owner {
            return Ok(Decision::Refuse {
                code: "not_permitted",
            });
        }
        // Open for seven days; a new request replaces it after that.
        if expired {
            return Ok(Decision::Refuse {
                code: "approval_expired",
            });
        }
        // R7: never the requester. The member the change is about
        // may not approve it either, except that with exactly two
        // Owners nobody else could (TEAM-05, Mwapsam 25 Dec 2026):
        // then the Owner being changed may approve their own
        // demotion, with their own step-up below. Never a
        // suspension or a removal: the member never decides those.
        let subject_approves = if subject_user == Some(approver) && !ends_membership {
            let owners: i64 = tx
                .fetch_scalar(
                    sqlx::query_scalar(
                        "SELECT count(DISTINCT user_id) \
                         FROM organization.member_permissions_v1 \
                         WHERE permission_code = $1 \
                           AND membership_status = 'active'",
                    )
                    .bind(TEAM_APPROVE),
                )
                .await?;
            owners == 2
        } else {
            false
        };
        if requester == approver || (subject_user == Some(approver) && !subject_approves) {
            return Ok(Decision::Refuse {
                code: "self_approval",
            });
        }
        if verdict == Verdict::Approve && !tx.consume_step_up().await? {
            return Ok(Decision::Refuse {
                code: "step_up_required",
            });
        }
    }
    // R7 with one exception (Mwapsam, 27 Dec 2026): a business with
    // exactly one active member decides its own requests, marked as
    // self-approved; a second active member brings the rule back.
    let self_approved = requester == approver;
    if self_approved {
        let members: i64 = tx
            .fetch_scalar(sqlx::query_scalar(
                "SELECT count(DISTINCT user_id) FROM organization.member_permissions_v1 \
                 WHERE membership_status = 'active'",
            ))
            .await?;
        if members > 1 {
            return Ok(Decision::Refuse {
                code: "self_approval",
            });
        }
    }
    if needs_step_up && !at_till && verdict == Verdict::Approve && !tx.consume_step_up().await? {
        return Ok(Decision::Refuse {
            code: "step_up_required",
        });
    }
    let decided = verdict.status();
    tx.execute(
        sqlx::query(
            "UPDATE workflow.approval_requests SET status = $2, \
             decided_by_user_id = $3, decided_at = clock_timestamp(), reason = $4, \
             version = version + 1 WHERE id = $1",
        )
        .bind(approval_id)
        .bind(decided)
        .bind(approver)
        .bind(&reason),
    )
    .await?;
    Ok(Decision::Commit {
        result: json!({ "approval_id": approval_id, "status": decided }),
        audit: if self_approved {
            Audit::new(verdict.command(), "approval_request", approval_id)
                .reason("self-approved: sole active member".into())
        } else {
            Audit::new(verdict.command(), "approval_request", approval_id)
        },
        events: vec![Event::new(
            "approval.decided",
            1,
            "approval_request",
            approval_id,
            i64::from(version) + 1,
            json!({
                "approval_id": approval_id,
                "kind": kind,
                "subject_id": subject_id,
                "subject_ref": subject_ref,
                "status": decided,
                "decided_by_user_id": approver,
            }),
        )],
    })
}
