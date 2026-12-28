//! Branches (04 §8.0.2; U6, decided 23 Dec 2026): `create_branch`,
//! `rename_branch`, `close_branch`, `change_connect_ref` (slice 2b) and the list. Every organization has a default branch from
//! the moment it exists (a trigger); roles stay organization-wide.

use scanpay_tx::{
    Audit, Command, CommandError, CommandTx, Completed, Decision, Fingerprint, ReadTx, SignedIn,
    domain::Shared,
};
use scanpay_types::{IdempotencyKey, new_id};
use serde::Serialize;
use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;

use crate::domain::branch::{BranchName, NewBranch};

/// DEC-31 (U6): Owner creates and renames branches.
const MANAGE: &str = "branch.manage";

/// One branch, as the API returns it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, sqlx::FromRow)]
pub struct Branch {
    pub branch_id: Uuid,
    pub code: String,
    pub name: String,
    pub status: String,
    pub is_default: bool,
    /// What a terminal types with its 6-digit code to connect here (slice
    /// 2b): unique across Scanpay, changed only by the Owner.
    pub connect_ref: String,
}

/// `create_branch`: permission `branch.manage`. The branch starts `active`
/// and is never the default; a code already used in the organization is
/// refused `branch_code_taken`, and the refusal is stored. No event yet:
/// nothing consumes `branch.created`.
pub async fn create_branch(
    pool: &PgPool,
    signed_in: &SignedIn,
    key: IdempotencyKey,
    correlation_id: &str,
    request: &NewBranch,
) -> Result<Completed, CommandError> {
    let command = Command::new(
        "create_branch",
        key,
        Fingerprint::new(1, &request.canonical()),
        correlation_id,
    );
    let creator = signed_in.user_id();
    CommandTx::run_member(
        pool,
        signed_in,
        MANAGE,
        command,
        |tx: &mut CommandTx<Shared>| {
            let request = request.clone();
            Box::pin(async move {
                let id = new_id();
                let inserted: Option<(String,)> = tx
                    .fetch_optional(
                        sqlx::query_as(
                            "INSERT INTO shared.branches \
                             (id, organization_id, code, name, status, is_default, \
                              created_by_user_id, created_at, version) \
                             VALUES ($1, $2, $3, $4, 'active', false, $5, clock_timestamp(), 1) \
                             ON CONFLICT (organization_id, code) DO NOTHING \
                             RETURNING connect_ref",
                        )
                        .bind(id)
                        .bind(tx.organization_id().as_uuid())
                        .bind(request.code())
                        .bind(request.name())
                        .bind(creator),
                    )
                    .await?;
                let Some((connect_ref,)) = inserted else {
                    return Ok(Decision::Refuse {
                        code: "branch_code_taken",
                    });
                };
                let branch = Branch {
                    branch_id: id,
                    code: request.code().to_owned(),
                    name: request.name().to_owned(),
                    status: "active".to_owned(),
                    is_default: false,
                    connect_ref,
                };
                Ok(Decision::Commit {
                    result: json!(branch),
                    audit: Audit::new("create_branch", "branch", id),
                    events: vec![],
                })
            })
        },
    )
    .await
}

/// `rename_branch`: permission `branch.manage`. The default branch may be
/// renamed; a closed one may not (`branch_closed`). A branch that isn't the
/// session organization's (row-level security hides it) is refused
/// `branch_not_found`, and the refusal is stored.
pub async fn rename_branch(
    pool: &PgPool,
    signed_in: &SignedIn,
    key: IdempotencyKey,
    correlation_id: &str,
    branch_id: Uuid,
    name: &BranchName,
) -> Result<Completed, CommandError> {
    let mut canonical = branch_id.as_bytes().to_vec();
    canonical.extend_from_slice(name.as_str().as_bytes());
    let command = Command::new(
        "rename_branch",
        key,
        Fingerprint::new(1, &canonical),
        correlation_id,
    );
    CommandTx::run_member(
        pool,
        signed_in,
        MANAGE,
        command,
        |tx: &mut CommandTx<Shared>| {
            let name = name.clone();
            Box::pin(async move {
                let found = tx
                    .fetch_optional(
                        sqlx::query_as::<_, (String,)>(
                            "SELECT status FROM shared.branches WHERE id = $1 FOR UPDATE",
                        )
                        .bind(branch_id),
                    )
                    .await?;
                match found.as_ref().map(|(status,)| status.as_str()) {
                    None => {
                        return Ok(Decision::Refuse {
                            code: "branch_not_found",
                        });
                    }
                    Some("closed") => {
                        return Ok(Decision::Refuse {
                            code: "branch_closed",
                        });
                    }
                    Some(_) => {}
                }
                let branch: Branch = tx
                    .fetch_optional(
                        sqlx::query_as(
                            "UPDATE shared.branches SET name = $2, version = version + 1 \
                             WHERE id = $1 \
                             RETURNING id AS branch_id, code, name, status, is_default, connect_ref",
                        )
                        .bind(branch_id)
                        .bind(name.as_str()),
                    )
                    .await?
                    .ok_or(sqlx::Error::RowNotFound)?;
                Ok(Decision::Commit {
                    result: json!(branch),
                    audit: Audit::new("rename_branch", "branch", branch_id),
                    events: vec![],
                })
            })
        },
    )
    .await
}

/// `close_branch` (U6, decided 23 Dec 2026; closing, 24 Dec 2026):
/// permission `branch.manage`; audited. Closing is final and changes nothing
/// else: a member's home branch is left as it is, and nothing is reopened.
/// Stored refusals: `branch_not_found` (also another organization's),
/// `branch_is_default` (the default branch always stays), `branch_closed`
/// (already closed), `branch_has_tills` (an active till is still in it: move
/// or retire it first). A closed branch can't be named for a new till, a till
/// move or a home branch.
pub async fn close_branch(
    pool: &PgPool,
    signed_in: &SignedIn,
    key: IdempotencyKey,
    correlation_id: &str,
    branch_id: Uuid,
) -> Result<Completed, CommandError> {
    let command = Command::new(
        "close_branch",
        key,
        Fingerprint::new(1, branch_id.as_bytes()),
        correlation_id,
    )
    .sensitive()
    .target("branch", branch_id);
    CommandTx::run_member(
        pool,
        signed_in,
        MANAGE,
        command,
        |tx: &mut CommandTx<Shared>| {
            Box::pin(async move {
                let found = tx
                    .fetch_optional(
                        sqlx::query_as::<_, (String, bool)>(
                            "SELECT status, is_default FROM shared.branches \
                             WHERE id = $1 FOR UPDATE",
                        )
                        .bind(branch_id),
                    )
                    .await?;
                let Some((status, is_default)) = found else {
                    return Ok(Decision::Refuse {
                        code: "branch_not_found",
                    });
                };
                if status == "closed" {
                    return Ok(Decision::Refuse {
                        code: "branch_closed",
                    });
                }
                if is_default {
                    return Ok(Decision::Refuse {
                        code: "branch_is_default",
                    });
                }
                let has_tills: bool = tx
                    .fetch_scalar(
                        sqlx::query_scalar(
                            "SELECT EXISTS (SELECT 1 FROM retail.till_v1 \
                             WHERE branch_ref = $1 AND status = 'active')",
                        )
                        .bind(branch_id),
                    )
                    .await?;
                if has_tills {
                    return Ok(Decision::Refuse {
                        code: "branch_has_tills",
                    });
                }
                let closed: Branch = tx
                    .fetch_optional(
                        sqlx::query_as(
                            "UPDATE shared.branches SET status = 'closed', version = version + 1 \
                             WHERE id = $1 \
                             RETURNING id AS branch_id, code, name, status, is_default, connect_ref",
                        )
                        .bind(branch_id),
                    )
                    .await?
                    .ok_or(sqlx::Error::RowNotFound)?;
                Ok(Decision::Commit {
                    result: json!(closed),
                    audit: Audit::new("close_branch", "branch", branch_id),
                    events: vec![],
                })
            })
        },
    )
    .await
}

/// The session organization's branches, the default first, then by code, for
/// any active member (05 §2: every role reads). Bounded at 500 rows and
/// unpaged (Proposed): an organization has a handful of branches.
/// `change_connect_ref` (slice 2b, decided by Mwapsam 27 Dec 2026):
/// permission `branch.manage` (Owner); sensitive and audited. The branch
/// gets a new connect reference, its open enrollment codes are cancelled,
/// and a pause after wrong codes ends (its count starts again). Connected
/// terminals are not affected. Stored refusals: `branch_not_found` (also
/// another organization's), `branch_closed`.
pub async fn change_connect_ref(
    pool: &PgPool,
    signed_in: &SignedIn,
    key: IdempotencyKey,
    correlation_id: &str,
    branch_id: Uuid,
) -> Result<Completed, CommandError> {
    let command = Command::new(
        "change_connect_ref",
        key,
        Fingerprint::new(1, branch_id.as_bytes()),
        correlation_id,
    )
    .sensitive()
    .target("branch", branch_id);
    CommandTx::run_member(
        pool,
        signed_in,
        MANAGE,
        command,
        |tx: &mut CommandTx<Shared>| {
            Box::pin(async move {
                let found = tx
                    .fetch_optional(
                        sqlx::query_as::<_, (String,)>(
                            "SELECT status FROM shared.branches WHERE id = $1 FOR UPDATE",
                        )
                        .bind(branch_id),
                    )
                    .await?;
                match found.as_ref().map(|(status,)| status.as_str()) {
                    None => {
                        return Ok(Decision::Refuse {
                            code: "branch_not_found",
                        });
                    }
                    Some("closed") => {
                        return Ok(Decision::Refuse {
                            code: "branch_closed",
                        });
                    }
                    Some(_) => {}
                }
                let branch: Branch = tx
                    .fetch_optional(
                        sqlx::query_as(
                            "UPDATE shared.branches SET connect_ref = shared.new_connect_ref(), \
                                 connect_ref_changed_at = clock_timestamp(), version = version + 1 \
                             WHERE id = $1 \
                             RETURNING id AS branch_id, code, name, status, is_default, connect_ref",
                        )
                        .bind(branch_id),
                    )
                    .await?
                    .ok_or(sqlx::Error::RowNotFound)?;
                tx.execute(
                    sqlx::query(
                        "UPDATE shared.device_enrollment_codes SET cancelled_at = clock_timestamp() \
                         WHERE branch_ref = $1 AND used_at IS NULL AND cancelled_at IS NULL",
                    )
                    .bind(branch_id),
                )
                .await?;
                Ok(Decision::Commit {
                    result: json!(branch),
                    audit: Audit::new("change_connect_ref", "branch", branch_id),
                    events: vec![],
                })
            })
        },
    )
    .await
}

pub async fn list_branches(
    pool: &PgPool,
    signed_in: &SignedIn,
) -> Result<Vec<Branch>, CommandError> {
    let mut tx = ReadTx::<Shared>::begin_member(pool, signed_in, None).await?;
    let branches = tx
        .fetch_all(sqlx::query_as(
            "SELECT id AS branch_id, code, name, status, is_default, connect_ref \
             FROM shared.branches \
             ORDER BY is_default DESC, code LIMIT 500",
        ))
        .await?;
    tx.finish().await?;
    Ok(branches)
}
