//! `look_up_business`: staff holding `manage_owners` find a business to act
//! on (slice S; decided by Mwapsam 2 Jan 2027). Every lookup is audited as
//! the staff member's, in no organization: what it was by and the ids it
//! found, never the number or TPIN. The ids are all the command keeps; names
//! are read afterwards, so a retry checks the grant again too.

use scanpay_tx::{
    Audit, Command, CommandError, CommandTx, Completed, Decision, Fingerprint, Outcome, ReadTx,
    SignedIn, domain::Shared,
};
use scanpay_types::{IdempotencyKey, new_id};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;

use super::owner_action::HOLDS;
use crate::domain::business_lookup::{BusinessLookup, MAX_FOUND};

/// An active Owner by name. Their number is with `organization_owners`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FoundOwner {
    pub user_id: Uuid,
    pub display_name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FoundBusiness {
    pub organization_id: Uuid,
    pub legal_name: String,
    pub trading_name: Option<String>,
    /// Empty until the business's first Owner has joined.
    pub owners: Vec<FoundOwner>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FoundBusinesses {
    pub businesses: Vec<FoundBusiness>,
    /// More match than are listed.
    pub more: bool,
}

/// What the command keeps.
#[derive(Deserialize)]
struct Kept {
    organization_ids: Vec<Uuid>,
    more: bool,
}

/// Looks a business up. Refused `not_permitted` without `manage_owners`.
/// Finding none is an answer, and is audited like any other.
pub async fn look_up_business(
    pool: &PgPool,
    signed_in: &SignedIn,
    key: IdempotencyKey,
    correlation_id: &str,
    lookup: &BusinessLookup,
) -> Result<FoundBusinesses, CommandError> {
    staff_read(pool, signed_in).await?.finish().await?;
    let canonical = format!("{}\0{}", lookup.by(), lookup.value());
    let command = Command::new(
        "look_up_business",
        key,
        Fingerprint::new(1, canonical.as_bytes()),
        correlation_id,
    )
    .sensitive();
    let completed = CommandTx::run_platform(
        pool,
        signed_in,
        command,
        move |tx: &mut CommandTx<Shared>| {
            let lookup = lookup.clone();
            Box::pin(async move {
                if !tx.fetch_scalar(sqlx::query_scalar(HOLDS)).await? {
                    return Ok(Decision::Refuse {
                        code: "not_permitted",
                    });
                }
                let sql = match lookup {
                    BusinessLookup::Tpin(_) => {
                        "SELECT id FROM shared.organizations WHERE tpin = $1 ORDER BY id LIMIT $2"
                    }
                    BusinessLookup::OwnerPhone(_) => {
                        "SELECT id FROM shared.businesses_owned_by_phone($1) AS f (id) \
                         ORDER BY id LIMIT $2"
                    }
                };
                let limit = i64::try_from(MAX_FOUND + 1).unwrap_or(i64::MAX);
                let found: Vec<(Uuid,)> = tx
                    .fetch_all(
                        sqlx::query_as(sql)
                            .bind(lookup.value().to_owned())
                            .bind(limit),
                    )
                    .await?;
                let more = found.len() > MAX_FOUND;
                let ids: Vec<Uuid> = found.into_iter().take(MAX_FOUND).map(|f| f.0).collect();
                let id = new_id();
                let listed = if ids.is_empty() {
                    "none".to_owned()
                } else {
                    let ids: Vec<String> = ids.iter().map(Uuid::to_string).collect();
                    ids.join(", ")
                };
                Ok(Decision::Commit {
                    result: json!({ "organization_ids": ids, "more": more }),
                    audit: Audit::new("look_up_business", "business_lookup", id)
                        .reason(format!("by {}; found {listed}", lookup.by())),
                    events: vec![],
                })
            })
        },
    )
    .await?;
    let kept: Kept = match completed {
        Completed {
            outcome: Outcome::Succeeded(result),
            ..
        } => serde_json::from_value(result)
            .map_err(|err| CommandError::Database(sqlx::Error::Decode(err.into())))?,
        // `not_permitted` is the only refusal above.
        Completed {
            outcome: Outcome::Refused(_),
            ..
        } => return Err(CommandError::Refused("not_permitted")),
    };
    named(pool, signed_in, kept).await
}

/// A read with no business in context, for a caller who holds the scope.
async fn staff_read(pool: &PgPool, signed_in: &SignedIn) -> Result<ReadTx<Shared>, CommandError> {
    let mut read = ReadTx::<Shared>::begin_user(pool, signed_in).await?;
    if read.fetch_scalar(sqlx::query_scalar(HOLDS)).await? {
        return Ok(read);
    }
    read.finish().await?;
    Err(CommandError::Refused("not_permitted"))
}

/// The names and today's active Owners of what was found.
async fn named(
    pool: &PgPool,
    signed_in: &SignedIn,
    kept: Kept,
) -> Result<FoundBusinesses, CommandError> {
    let mut read = staff_read(pool, signed_in).await?;
    let names: Vec<(Uuid, String, Option<String>)> = read
        .fetch_all(
            sqlx::query_as(
                "SELECT id, legal_name, trading_name FROM shared.organizations \
                 WHERE id = ANY ($1) ORDER BY id",
            )
            .bind(kept.organization_ids.clone()),
        )
        .await?;
    let owners: Vec<(Uuid, Uuid, Option<String>)> = read
        .fetch_all(
            sqlx::query_as(
                "SELECT organization_id, user_id, display_name \
                 FROM shared.owners_of_businesses($1) ORDER BY user_id",
            )
            .bind(kept.organization_ids),
        )
        .await?;
    read.finish().await?;
    let businesses = names
        .into_iter()
        .map(|(id, legal_name, trading_name)| FoundBusiness {
            organization_id: id,
            legal_name,
            trading_name,
            owners: owners
                .iter()
                .filter(|owner| owner.0 == id)
                .map(|(_, user_id, display_name)| FoundOwner {
                    user_id: *user_id,
                    display_name: display_name.clone(),
                })
                .collect(),
        })
        .collect();
    Ok(FoundBusinesses {
        businesses,
        more: kept.more,
    })
}
