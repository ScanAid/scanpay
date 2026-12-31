//! Tills (04 §8.4): `create_till` and the list of an organization's tills.

use scanpay_tx::{
    Audit, Cashier, Command, CommandError, CommandTx, Completed, Decision, Fingerprint, ReadTx,
    SignedIn, domain::Retail,
};
use scanpay_types::{IdempotencyKey, new_id};
use serde::Serialize;
use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;

use crate::domain::till::NewTill;

/// DEC-31: Owner and Manager create and edit tills.
const MANAGE: &str = "till.manage";

/// One till, as the API returns it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, sqlx::FromRow)]
pub struct Till {
    pub till_id: Uuid,
    pub code: String,
    pub name: String,
    pub status: String,
    pub branch_id: Uuid,
}

/// `create_till` (04 §8.4; POS-08; U6): permission `till.manage`. The till
/// starts `active` with receipt counter 1, in `branch_id` or, when none is
/// named, the organization's default branch. A branch that isn't the
/// organization's, or isn't active, is refused `branch_not_found`; a code
/// already used in the organization is refused `till_code_taken`; both
/// refusals are stored. No event: nothing consumes one yet.
pub async fn create_till(
    pool: &PgPool,
    signed_in: &SignedIn,
    key: IdempotencyKey,
    correlation_id: &str,
    request: &NewTill,
    branch_id: Option<Uuid>,
) -> Result<Completed, CommandError> {
    // Without a branch the fingerprint is what it was before U6, so a retry of
    // an older request still matches.
    let mut canonical = request.canonical();
    if let Some(branch_id) = branch_id {
        canonical.extend_from_slice(b"|branch=");
        canonical.extend_from_slice(branch_id.as_bytes());
    }
    let command = Command::new(
        "create_till",
        key,
        Fingerprint::new(1, &canonical),
        correlation_id,
    );
    let creator = signed_in.user_id();
    CommandTx::run_member(
        pool,
        signed_in,
        MANAGE,
        command,
        |tx: &mut CommandTx<Retail>| {
            let request = request.clone();
            Box::pin(async move {
                let branch = match branch_id {
                    Some(branch_id) => {
                        tx.fetch_optional(
                            sqlx::query_as::<_, (Uuid,)>(
                                "SELECT id FROM shared.branch_v1 WHERE id = $1 AND status = 'active'",
                            )
                            .bind(branch_id),
                        )
                        .await?
                    }
                    None => {
                        tx.fetch_optional(sqlx::query_as::<_, (Uuid,)>(
                            "SELECT id FROM shared.branch_v1 WHERE is_default",
                        ))
                        .await?
                    }
                };
                let Some((branch,)) = branch else {
                    return Ok(Decision::Refuse {
                        code: "branch_not_found",
                    });
                };
                let id = new_id();
                // ON CONFLICT, so a taken code is a refusal, not an error that
                // would abort the transaction; concurrent creates wait on the
                // unique index and the loser sees the winner's row.
                let inserted = tx
                    .execute(
                        sqlx::query(
                            "INSERT INTO retail.tills \
                         (id, organization_id, branch_ref, code, name, status, next_receipt_seq, \
                          created_by_user_id, created_at, version) \
                         VALUES ($1, $2, $6, $3, $4, 'active', 1, $5, clock_timestamp(), 1) \
                         ON CONFLICT (organization_id, code) DO NOTHING",
                        )
                        .bind(id)
                        .bind(tx.organization_id().as_uuid())
                        .bind(request.code())
                        .bind(request.name())
                        .bind(creator)
                        .bind(branch),
                    )
                    .await?;
                if inserted == 0 {
                    return Ok(Decision::Refuse {
                        code: "till_code_taken",
                    });
                }
                let till = Till {
                    till_id: id,
                    code: request.code().to_owned(),
                    name: request.name().to_owned(),
                    status: "active".to_owned(),
                    branch_id: branch,
                };
                Ok(Decision::Commit {
                    result: json!(till),
                    audit: Audit::new("create_till", "till", id),
                    events: vec![],
                })
            })
        },
    )
    .await
}

/// The session organization's tills, by code, for any active member: every
/// role reads tills (05 §2).
/// Bounded at 500 rows and unpaged (Proposed, 05 §2): an organization has a
/// handful of tills; cursor pagination comes if one ever nears the bound.
pub async fn list_tills(pool: &PgPool, signed_in: &SignedIn) -> Result<Vec<Till>, CommandError> {
    let mut tx = ReadTx::<Retail>::begin_member(pool, signed_in, None).await?;
    let tills = tx
        .fetch_all(sqlx::query_as(
            "SELECT id AS till_id, code, name, status, branch_ref AS branch_id \
             FROM retail.tills ORDER BY code LIMIT 500",
        ))
        .await?;
    tx.finish().await?;
    Ok(tills)
}

/// The till a terminal is at, and the product its business runs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, sqlx::FromRow)]
pub struct CurrentTill {
    #[serde(flatten)]
    #[sqlx(flatten)]
    pub till: Till,
    /// `None` when the organization has no stored product.
    pub product: Option<String>,
}

/// The cashier's own till (POS-26: the terminal shows its business's product),
/// whether or not a till session is open there.
pub async fn current_till(pool: &PgPool, cashier: &Cashier) -> Result<CurrentTill, CommandError> {
    let mut tx = ReadTx::<Retail>::begin_pos(pool, cashier, None).await?;
    let till = tx
        .fetch_optional(
            sqlx::query_as(
                "SELECT id AS till_id, code, name, status, branch_ref AS branch_id, \
                        (SELECT product FROM organization.organization_product_v1) AS product \
                 FROM retail.tills WHERE id = $1",
            )
            .bind(cashier.till_id()),
        )
        .await?
        .ok_or(sqlx::Error::RowNotFound)?;
    tx.finish().await?;
    Ok(till)
}

/// `move_till` (04 §8.4; U6): permission `till.manage`. Moves a till to
/// another active branch of the organization. A till with a till session open
/// or being counted stays where it is (`till_session_open`); the till's row is
/// locked, and opening a session takes a share lock on it, so a session cannot
/// open between the check and the move. Sales and till sessions keep the
/// branch they were made in. Refusals `till_not_found` and `branch_not_found`
/// are stored. No event: nothing consumes one yet.
pub async fn move_till(
    pool: &PgPool,
    signed_in: &SignedIn,
    key: IdempotencyKey,
    correlation_id: &str,
    till_id: Uuid,
    branch_id: Uuid,
) -> Result<Completed, CommandError> {
    let mut canonical = till_id.as_bytes().to_vec();
    canonical.extend_from_slice(branch_id.as_bytes());
    let command = Command::new(
        "move_till",
        key,
        Fingerprint::new(1, &canonical),
        correlation_id,
    );
    CommandTx::run_member(
        pool,
        signed_in,
        MANAGE,
        command,
        |tx: &mut CommandTx<Retail>| {
            Box::pin(async move {
                let till = tx
                    .fetch_optional(
                        sqlx::query_as::<_, (Uuid,)>(
                            "SELECT id FROM retail.tills WHERE id = $1 FOR UPDATE",
                        )
                        .bind(till_id),
                    )
                    .await?;
                if till.is_none() {
                    return Ok(Decision::Refuse {
                        code: "till_not_found",
                    });
                }
                let branch = tx
                    .fetch_optional(
                        sqlx::query_as::<_, (Uuid,)>(
                            "SELECT id FROM shared.branch_v1 WHERE id = $1 AND status = 'active'",
                        )
                        .bind(branch_id),
                    )
                    .await?;
                if branch.is_none() {
                    return Ok(Decision::Refuse {
                        code: "branch_not_found",
                    });
                }
                let was: Uuid = tx
                    .fetch_scalar(
                        sqlx::query_scalar("SELECT branch_ref FROM retail.tills WHERE id = $1")
                            .bind(till_id),
                    )
                    .await?;
                let in_use: bool = tx
                    .fetch_scalar(
                        sqlx::query_scalar(
                            "SELECT EXISTS (SELECT 1 FROM retail.till_sessions \
                             WHERE till_id = $1 AND state IN ('open', 'counting'))",
                        )
                        .bind(till_id),
                    )
                    .await?;
                if in_use {
                    return Ok(Decision::Refuse {
                        code: "till_session_open",
                    });
                }
                let moved: Till = tx
                    .fetch_optional(
                        sqlx::query_as(
                            "UPDATE retail.tills SET branch_ref = $2, version = version + 1 \
                             WHERE id = $1 \
                             RETURNING id AS till_id, code, name, status, branch_ref AS branch_id",
                        )
                        .bind(till_id)
                        .bind(branch_id),
                    )
                    .await?
                    .ok_or(sqlx::Error::RowNotFound)?;
                Ok(Decision::Commit {
                    result: json!(moved),
                    audit: Audit::new("move_till", "till", till_id)
                        .reason(format!("from {was} to {branch_id}")),
                    events: vec![],
                })
            })
        },
    )
    .await
}
