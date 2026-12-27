//! Restaurant modifiers (04 §8.4; V5, decided by Mwapsam 26 Dec 2026; the
//! rules chosen the same day): the organization's list. Owners and Managers
//! add and retire modifiers (`catalogue.manage`); every member reads the list
//! (`catalogue.read`), and so does a till with its cashier token, to offer
//! them. A modifier's name and price change never change; retiring is final
//! and frees its name. Every command and read first checks the organization
//! runs Restaurant (POS-26).

use scanpay_tx::{
    Audit, Command, CommandError, CommandTx, Completed, Decision, Fingerprint, ReadTx, SignedIn,
    domain::Retail,
};
use scanpay_types::{IdempotencyKey, Product, new_id};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use super::organization_product::{require_product, require_product_for_read};
use super::product::ProductReader;
use crate::domain::restaurant_modifier::ModifierName;

const MANAGE: &str = "catalogue.manage";
const READ: &str = "catalogue.read";

/// The most modifiers one read returns. A menu has a few dozen; cursor
/// pagination comes if one ever nears this (Proposed, 05 §2).
const LIST_LIMIT: i64 = 500;

/// One modifier as the API shows it.
macro_rules! modifier_json {
    () => {
        "SELECT json_build_object( \
           'modifier_id', m.id, \
           'name', m.name, \
           'price_change_minor', m.price_change_minor, \
           'currency', m.currency::text, \
           'status', m.status, \
           'version', m.version, \
           'created_at', to_char(m.created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"') \
         )::text FROM retail.restaurant_modifiers m"
    };
}

fn parse(text: &str) -> Result<Value, sqlx::Error> {
    serde_json::from_str(text).map_err(|e| sqlx::Error::Decode(Box::new(e)))
}

async fn shown(tx: &mut CommandTx<Retail>, modifier: Uuid) -> Result<Value, sqlx::Error> {
    let text: String = tx
        .fetch_scalar(
            sqlx::query_scalar(concat!(modifier_json!(), " WHERE m.id = $1")).bind(modifier),
        )
        .await?;
    parse(&text)
}

/// `create_modifier` (V5): permission `catalogue.manage`. `price_change` is
/// 0 to K100,000 a unit, checked by the caller. Refusals stored:
/// `product_not_enabled`, `modifier_name_taken` (an active one has the name,
/// ignoring case). Audited.
pub async fn create_modifier(
    pool: &PgPool,
    signed_in: &SignedIn,
    key: IdempotencyKey,
    correlation_id: &str,
    name: &ModifierName,
    price_change: i64,
) -> Result<Completed, CommandError> {
    let canonical = format!("{}|{price_change}", name.as_str());
    let command = Command::new(
        "create_modifier",
        key,
        Fingerprint::new(1, canonical.as_bytes()),
        correlation_id,
    );
    let creator = signed_in.user_id();
    CommandTx::run_member(
        pool,
        signed_in,
        MANAGE,
        command,
        |tx: &mut CommandTx<Retail>| {
            let name = name.clone();
            Box::pin(async move {
                if let Some(refusal) = require_product(tx, Product::Restaurant).await? {
                    return Ok(refusal);
                }
                let organization = tx.organization_id().as_uuid();
                // Names are compared and taken one command at a time.
                tx.execute(
                    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
                        .bind(format!("restaurant_modifiers:{organization}")),
                )
                .await?;
                let taken: bool = tx
                    .fetch_scalar(
                        sqlx::query_scalar(
                            "SELECT EXISTS (SELECT 1 FROM retail.restaurant_modifiers \
                             WHERE status = 'active' AND lower(name) = lower($1))",
                        )
                        // Lowered by PostgreSQL on both sides, as the index does.
                        .bind(name.as_str()),
                    )
                    .await?;
                if taken {
                    return Ok(Decision::Refuse {
                        code: "modifier_name_taken",
                    });
                }
                let id = new_id();
                tx.execute(
                    sqlx::query(
                        "INSERT INTO retail.restaurant_modifiers \
                           (id, organization_id, name, price_change_minor, currency, status, \
                            created_by_user_id, created_at, version) \
                         VALUES ($1, $2, $3, $4, 'ZMW', 'active', $5, clock_timestamp(), 1)",
                    )
                    .bind(id)
                    .bind(organization)
                    .bind(name.as_str())
                    .bind(price_change)
                    .bind(creator),
                )
                .await?;
                Ok(Decision::Commit {
                    result: shown(tx, id).await?,
                    audit: Audit::new("create_modifier", "restaurant_modifier", id),
                    events: vec![],
                })
            })
        },
    )
    .await
}

/// `retire_modifier` (V5): permission `catalogue.manage`, with the
/// modifier's current `version`. Final: a retired modifier goes on no new
/// line, and lines that carry it keep it as it was. Refusals stored:
/// `product_not_enabled`, `modifier_not_found`, `modifier_retired`,
/// `version_conflict`. Audited.
pub async fn retire_modifier(
    pool: &PgPool,
    signed_in: &SignedIn,
    key: IdempotencyKey,
    correlation_id: &str,
    modifier_id: Uuid,
    version: i32,
) -> Result<Completed, CommandError> {
    let canonical = format!("{modifier_id}|{version}");
    let command = Command::new(
        "retire_modifier",
        key,
        Fingerprint::new(1, canonical.as_bytes()),
        correlation_id,
    );
    let user = signed_in.user_id();
    CommandTx::run_member(
        pool,
        signed_in,
        MANAGE,
        command,
        |tx: &mut CommandTx<Retail>| {
            Box::pin(async move {
                if let Some(refusal) = require_product(tx, Product::Restaurant).await? {
                    return Ok(refusal);
                }
                let row: Option<(String, i32)> = tx
                    .fetch_optional(
                        sqlx::query_as(
                            "SELECT status, version FROM retail.restaurant_modifiers \
                             WHERE id = $1 FOR UPDATE",
                        )
                        .bind(modifier_id),
                    )
                    .await?;
                let Some((status, current)) = row else {
                    return Ok(Decision::Refuse {
                        code: "modifier_not_found",
                    });
                };
                if status == "retired" {
                    return Ok(Decision::Refuse {
                        code: "modifier_retired",
                    });
                }
                if current != version {
                    return Ok(Decision::Refuse {
                        code: "version_conflict",
                    });
                }
                tx.execute(
                    sqlx::query(
                        "UPDATE retail.restaurant_modifiers \
                         SET status = 'retired', retired_by_user_id = $2, \
                             retired_at = clock_timestamp(), version = version + 1 \
                         WHERE id = $1",
                    )
                    .bind(modifier_id)
                    .bind(user),
                )
                .await?;
                Ok(Decision::Commit {
                    result: shown(tx, modifier_id).await?,
                    audit: Audit::new("retire_modifier", "restaurant_modifier", modifier_id),
                    events: vec![],
                })
            })
        },
    )
    .await
}

/// The organization's modifiers by name, at most 500, only active ones if
/// `active_only`, as `{"modifiers": [...]}`. Permission `catalogue.read`
/// (every role) for a member; a till reads with its cashier token.
/// `product_not_enabled` outside Restaurant.
pub async fn list_modifiers(
    pool: &PgPool,
    reader: ProductReader<'_>,
    active_only: bool,
) -> Result<Value, CommandError> {
    let mut tx = match reader {
        ProductReader::Member(signed_in) => {
            ReadTx::<Retail>::begin_member(pool, signed_in, Some(READ)).await?
        }
        ProductReader::Terminal(cashier) => {
            ReadTx::<Retail>::begin_pos(pool, cashier, Some(READ)).await?
        }
    };
    require_product_for_read(&mut tx, Product::Restaurant).await?;
    let rows: Vec<(String,)> = tx
        .fetch_all(
            sqlx::query_as(concat!(
                modifier_json!(),
                " WHERE (NOT $1 OR m.status = 'active') ORDER BY lower(m.name), m.id LIMIT $2"
            ))
            .bind(active_only)
            .bind(LIST_LIMIT),
        )
        .await?;
    tx.finish().await?;
    let modifiers = rows
        .iter()
        .map(|(text,)| parse(text))
        .collect::<Result<Vec<_>, _>>()
        .map_err(CommandError::Database)?;
    Ok(json!({ "modifiers": modifiers }))
}
