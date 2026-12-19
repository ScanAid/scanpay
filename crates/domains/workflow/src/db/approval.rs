//! Approval requests (Workflow Draft 0.3, brought forward to Phase 1 for
//! cash-up variances and to Phase 2 for cash refunds; decided by Mwapsam
//! 19 Dec 2026). An approval authorizes one exact thing once and never moves
//! money (R4): a `till_variance` request names a till session and the one
//! count it approves; a `cash_refund` request names one refund. retail
//! rechecks and acts when it consumes `approval.decided`. DEC-37 stays at
//! its safe default: every variance and every refund is approved.

use scanpay_tx::{
    Audit, Command, CommandError, CommandTx, Completed, Decision, Event, Fingerprint, ReadTx,
    SignedIn, SystemCommand, domain::Workflow,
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

/// A held variance, as retail's `till_session.variance_held` v1 carries it.
#[derive(Debug, Clone)]
pub struct HeldVariance {
    pub till_session_id: Uuid,
    pub count_id: Uuid,
    pub currency: String,
    pub variance_minor: i64,
    pub counted_by_user_id: Uuid,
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
                          amount_minor, requested_by_user_id, status, created_at, version) \
                         VALUES ($1, $2, 'till_variance', $3, $4, $5, $6, $7, 'pending', \
                                 clock_timestamp(), 1)",
                    )
                    .bind(id)
                    .bind(org)
                    .bind(held.till_session_id)
                    .bind(held.count_id)
                    .bind(&held.currency)
                    .bind(held.variance_minor)
                    .bind(held.counted_by_user_id),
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
    let mut canonical = refund.refund_id.as_bytes().to_vec();
    canonical.extend_from_slice(refund.currency.as_bytes());
    canonical.extend_from_slice(&refund.amount_minor.to_be_bytes());
    canonical.extend_from_slice(refund.requested_by_user_id.as_bytes());
    let command = SystemCommand::new(
        "request_refund_approval",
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
                         VALUES ($1, $2, 'cash_refund', $3, $3, $4, $5, $6, 'pending', \
                                 clock_timestamp(), 1)",
                    )
                    .bind(id)
                    .bind(tx.organization_id().as_uuid())
                    .bind(refund.refund_id)
                    .bind(&refund.currency)
                    .bind(refund.amount_minor)
                    .bind(refund.requested_by_user_id),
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

/// A pending approval request, as `GET /v1/approvals` lists it.
#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct Approval {
    pub approval_id: Uuid,
    pub kind: String,
    pub subject_id: Uuid,
    pub subject_ref: Uuid,
    pub currency: String,
    pub amount_minor: i64,
    pub requested_by_user_id: Uuid,
    pub created_at: String,
}

/// The organization's pending requests, newest first, at most 500.
/// Permission `cash.approve`.
pub async fn list_approvals(
    pool: &PgPool,
    signed_in: &SignedIn,
) -> Result<Vec<Approval>, CommandError> {
    let mut tx = ReadTx::<Workflow>::begin_member(pool, signed_in, Some(APPROVE)).await?;
    let pending = tx
        .fetch_all(sqlx::query_as(
            "SELECT id AS approval_id, kind, subject_id, subject_ref, currency::text AS currency, \
                    amount_minor, requested_by_user_id, \
                    to_char(created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"') \
                        AS created_at \
             FROM workflow.approval_requests WHERE status = 'pending' \
             ORDER BY created_at DESC, id LIMIT 500",
        ))
        .await?;
    tx.finish().await?;
    Ok(pending)
}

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
/// another organization's), `approval_not_pending`, `self_approval` (the
/// requester decides their own request, R7; for a variance only, the
/// organization's only member may, DEC-31; never for a cash refund, N1's
/// safe default). Publishes `approval.decided`; the decision moves no money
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
    let approver = signed_in.user_id();
    let reason = reason.as_str().to_owned();
    CommandTx::run_member(
        pool,
        signed_in,
        APPROVE,
        command,
        move |tx: &mut CommandTx<Workflow>| {
            let reason = reason.clone();
            Box::pin(async move {
                let request: Option<(String, String, Uuid, Uuid, Uuid, i32)> = tx
                    .fetch_optional(
                        sqlx::query_as(
                            "SELECT status, kind, subject_id, subject_ref, requested_by_user_id, \
                                    version \
                             FROM workflow.approval_requests WHERE id = $1 FOR UPDATE",
                        )
                        .bind(approval_id),
                    )
                    .await?;
                let Some((status, kind, subject_id, subject_ref, requester, version)) = request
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
                if requester == approver && kind == "cash_refund" {
                    return Ok(Decision::Refuse {
                        code: "self_approval",
                    });
                }
                if requester == approver {
                    let members: i64 = tx
                        .fetch_scalar(sqlx::query_scalar(
                            "SELECT count(DISTINCT user_id) FROM organization.member_permissions_v1",
                        ))
                        .await?;
                    if members > 1 {
                        return Ok(Decision::Refuse {
                            code: "self_approval",
                        });
                    }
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
                    audit: Audit::new(verdict.command(), "approval_request", approval_id),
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
            })
        },
    )
    .await
}
