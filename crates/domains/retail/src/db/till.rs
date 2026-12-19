//! Tills (04 §8.4): `create_till` and the list of an organization's tills.

use scanpay_tx::{
    Audit, Command, CommandError, CommandTx, Completed, Decision, Fingerprint, ReadTx, SignedIn,
    domain::Retail,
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
}

/// `create_till` (04 §8.4; POS-08): permission `till.manage`. The till
/// starts `active` with receipt counter 1; a code already used in the
/// organization is refused `till_code_taken`, and the refusal is stored.
/// No event: nothing consumes one yet.
pub async fn create_till(
    pool: &PgPool,
    signed_in: &SignedIn,
    key: IdempotencyKey,
    correlation_id: &str,
    request: &NewTill,
) -> Result<Completed, CommandError> {
    let command = Command::new(
        "create_till",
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
        |tx: &mut CommandTx<Retail>| {
            let request = request.clone();
            Box::pin(async move {
                let id = new_id();
                // ON CONFLICT, so a taken code is a refusal, not an error that
                // would abort the transaction; concurrent creates wait on the
                // unique index and the loser sees the winner's row.
                let inserted = tx
                    .execute(
                        sqlx::query(
                            "INSERT INTO retail.tills \
                         (id, organization_id, code, name, status, next_receipt_seq, \
                          created_by_user_id, created_at, version) \
                         VALUES ($1, $2, $3, $4, 'active', 1, $5, clock_timestamp(), 1) \
                         ON CONFLICT (organization_id, code) DO NOTHING",
                        )
                        .bind(id)
                        .bind(tx.organization_id().as_uuid())
                        .bind(request.code())
                        .bind(request.name())
                        .bind(creator),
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
            "SELECT id AS till_id, code, name, status FROM retail.tills ORDER BY code LIMIT 500",
        ))
        .await?;
    tx.finish().await?;
    Ok(tills)
}
