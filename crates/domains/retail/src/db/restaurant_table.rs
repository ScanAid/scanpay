//! Restaurant tables (04 §8.4; V5, decided by Mwapsam 26 Dec 2026): a table
//! is a named place in a branch. Owner and Manager create, rename and close
//! them (`table.manage`); every active member reads them. Every command and
//! read first checks the organization runs Restaurant (POS-26). Closing is
//! final, and an active table's name is unique in its branch, ignoring case.

use scanpay_tx::{
    Audit, Command, CommandError, CommandTx, Completed, Decision, Fingerprint, ReadTx, SignedIn,
    domain::Retail,
};
use scanpay_types::{IdempotencyKey, Product, new_id};
use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

use super::organization_product::{require_product, require_product_for_read};
use super::product::ProductReader;
use super::restaurant_guest::close_idle;
use crate::domain::restaurant::TableName;

const MANAGE: &str = "table.manage";

/// The most tables one read returns. A venue has a few dozen; cursor
/// pagination comes if one ever nears this (Proposed, 05 §2).
const LIST_LIMIT: i64 = 500;

/// One table as the API shows it; `$` placeholders are the caller's.
macro_rules! table_json {
    () => {
        "SELECT json_build_object( \
           'table_id', t.id, \
           'name', t.name, \
           'branch_id', t.branch_ref, \
           'status', t.status, \
           'version', t.version, \
           'created_at', to_char(t.created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"') \
         )::text FROM retail.restaurant_tables t"
    };
}

fn parse(text: &str) -> Result<Value, sqlx::Error> {
    serde_json::from_str(text).map_err(|e| sqlx::Error::Decode(Box::new(e)))
}

/// Names in one branch are compared and changed one command at a time, so a
/// create racing a rename of the same name can't both pass the check.
async fn lock_branch_names(tx: &mut CommandTx<Retail>, branch: Uuid) -> Result<(), sqlx::Error> {
    let organization = tx.organization_id().as_uuid();
    tx.execute(
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(format!("restaurant_tables:{organization}:{branch}")),
    )
    .await?;
    Ok(())
}

async fn name_taken(
    tx: &mut CommandTx<Retail>,
    branch: Uuid,
    name: &TableName,
    except: Option<Uuid>,
) -> Result<bool, sqlx::Error> {
    tx.fetch_scalar(
        sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM retail.restaurant_tables \
             WHERE branch_ref = $1 AND status = 'active' AND lower(name) = lower($2) \
               AND ($3::uuid IS NULL OR id <> $3))",
        )
        .bind(branch)
        // Lowered by PostgreSQL on both sides, as the unique index does:
        // Rust's lowering differs for some text (a Greek final sigma).
        .bind(name.as_str())
        .bind(except),
    )
    .await
}

async fn shown(tx: &mut CommandTx<Retail>, table: Uuid) -> Result<Value, sqlx::Error> {
    let text: String = tx
        .fetch_scalar(sqlx::query_scalar(concat!(table_json!(), " WHERE t.id = $1")).bind(table))
        .await?;
    parse(&text)
}

/// `create_restaurant_table`: permission `table.manage`. The table goes in
/// `branch_id` (an active branch of the organization) or, left out, the
/// default branch. Refusals `branch_not_found` and `table_name_taken` are
/// stored. Audited. No event: nothing consumes one yet.
pub async fn create_restaurant_table(
    pool: &PgPool,
    signed_in: &SignedIn,
    key: IdempotencyKey,
    correlation_id: &str,
    name: &TableName,
    branch_id: Option<Uuid>,
) -> Result<Completed, CommandError> {
    let canonical = format!(
        "{}|{}",
        name.as_str(),
        branch_id.map(|b| b.to_string()).unwrap_or_default()
    );
    let command = Command::new(
        "create_restaurant_table",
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
            // The handler owns its inputs, and reruns on a retry.
            let name = name.clone();
            Box::pin(async move {
                if let Some(refusal) = require_product(tx, Product::Restaurant).await? {
                    return Ok(refusal);
                }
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
                lock_branch_names(tx, branch).await?;
                if name_taken(tx, branch, &name, None).await? {
                    return Ok(Decision::Refuse {
                        code: "table_name_taken",
                    });
                }
                let id = new_id();
                tx.execute(
                    sqlx::query(
                        "INSERT INTO retail.restaurant_tables \
                         (id, organization_id, branch_ref, name, status, version, \
                          created_by_user_id, created_at) \
                         VALUES ($1, $2, $3, $4, 'active', 1, $5, clock_timestamp())",
                    )
                    .bind(id)
                    .bind(tx.organization_id().as_uuid())
                    .bind(branch)
                    .bind(name.as_str())
                    .bind(creator),
                )
                .await?;
                Ok(Decision::Commit {
                    result: shown(tx, id).await?,
                    audit: Audit::new("create_restaurant_table", "restaurant_table", id),
                    events: vec![],
                })
            })
        },
    )
    .await
}

/// What a rename or a close finds on the table's row, locked.
struct Found {
    branch: Uuid,
    status: String,
    version: i32,
}

/// Locks the table's row and checks it may change: it exists, is active and
/// is at `version`. `Err` is the refusal code to store.
async fn lock_for_change(
    tx: &mut CommandTx<Retail>,
    table: Uuid,
    version: i32,
) -> Result<Result<Found, &'static str>, sqlx::Error> {
    let row = tx
        .fetch_optional(
            sqlx::query_as::<_, (Uuid, String, i32)>(
                "SELECT branch_ref, status, version FROM retail.restaurant_tables \
                 WHERE id = $1 FOR UPDATE",
            )
            .bind(table),
        )
        .await?;
    let Some((branch, status, current)) = row else {
        return Ok(Err("table_not_found"));
    };
    if status == "closed" {
        return Ok(Err("table_closed"));
    }
    if current != version {
        return Ok(Err("version_conflict"));
    }
    Ok(Ok(Found {
        branch,
        status,
        version: current,
    }))
}

/// `rename_restaurant_table`: permission `table.manage`. Needs the table's
/// current `version`. Refusals `table_not_found`, `table_closed`,
/// `version_conflict` and `table_name_taken` are stored. Audited.
pub async fn rename_restaurant_table(
    pool: &PgPool,
    signed_in: &SignedIn,
    key: IdempotencyKey,
    correlation_id: &str,
    table_id: Uuid,
    version: i32,
    name: &TableName,
) -> Result<Completed, CommandError> {
    let canonical = format!("{table_id}|{version}|{}", name.as_str());
    let command = Command::new(
        "rename_restaurant_table",
        key,
        Fingerprint::new(1, canonical.as_bytes()),
        correlation_id,
    );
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
                // The branch is only known from the row, so read it first
                // (unlocked) to take the name lock before the row lock; the
                // row is then re-read locked and must still match.
                let branch = tx
                    .fetch_optional(
                        sqlx::query_as::<_, (Uuid,)>(
                            "SELECT branch_ref FROM retail.restaurant_tables WHERE id = $1",
                        )
                        .bind(table_id),
                    )
                    .await?;
                let Some((branch,)) = branch else {
                    return Ok(Decision::Refuse {
                        code: "table_not_found",
                    });
                };
                lock_branch_names(tx, branch).await?;
                let found = match lock_for_change(tx, table_id, version).await? {
                    Ok(found) => found,
                    Err(code) => return Ok(Decision::Refuse { code }),
                };
                debug_assert_eq!(found.branch, branch);
                if name_taken(tx, found.branch, &name, Some(table_id)).await? {
                    return Ok(Decision::Refuse {
                        code: "table_name_taken",
                    });
                }
                tx.execute(
                    sqlx::query(
                        "UPDATE retail.restaurant_tables SET name = $2, version = version + 1 \
                         WHERE id = $1",
                    )
                    .bind(table_id)
                    .bind(name.as_str()),
                )
                .await?;
                Ok(Decision::Commit {
                    result: shown(tx, table_id).await?,
                    audit: Audit::new("rename_restaurant_table", "restaurant_table", table_id),
                    events: vec![],
                })
            })
        },
    )
    .await
}

/// `close_restaurant_table`: permission `table.manage`. Final: a closed table
/// is never reopened, renamed or used again, and its name is free. Needs the
/// table's current `version`. Refusals `table_not_found`, `table_closed`,
/// `version_conflict`, `table_has_open_order` and `guest_orders_waiting` (V32,
/// M3) are stored. Audited.
pub async fn close_restaurant_table(
    pool: &PgPool,
    signed_in: &SignedIn,
    key: IdempotencyKey,
    correlation_id: &str,
    table_id: Uuid,
    version: i32,
) -> Result<Completed, CommandError> {
    let canonical = format!("{table_id}|{version}");
    let command = Command::new(
        "close_restaurant_table",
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
                let found = match lock_for_change(tx, table_id, version).await? {
                    Ok(found) => found,
                    Err(code) => return Ok(Decision::Refuse { code }),
                };
                debug_assert_eq!((found.status.as_str(), found.version), ("active", version));
                // Opening an order locks this row too, so the two never pass
                // each other.
                let busy: bool = tx
                    .fetch_scalar(
                        sqlx::query_scalar(
                            "SELECT EXISTS (SELECT 1 FROM retail.restaurant_orders \
                             WHERE table_id = $1 AND status = 'open')",
                        )
                        .bind(table_id),
                    )
                    .await?;
                if busy {
                    return Ok(Decision::Refuse {
                        code: "table_has_open_order",
                    });
                }
                // Guests' orders lock this row too. Here it has no open order,
                // so a sitting still live has one waiting for staff.
                close_idle(tx, table_id, user).await?;
                let guests_wait: bool = tx
                    .fetch_scalar(
                        sqlx::query_scalar(
                            "SELECT EXISTS (SELECT 1 FROM retail.restaurant_sittings \
                             WHERE table_id = $1 AND state = 'waiting')",
                        )
                        .bind(table_id),
                    )
                    .await?;
                if guests_wait {
                    return Ok(Decision::Refuse {
                        code: "guest_orders_waiting",
                    });
                }
                tx.execute(
                    sqlx::query(
                        "UPDATE retail.restaurant_tables \
                         SET status = 'closed', closed_at = clock_timestamp(), \
                             version = version + 1 \
                         WHERE id = $1",
                    )
                    .bind(table_id),
                )
                .await?;
                Ok(Decision::Commit {
                    result: shown(tx, table_id).await?,
                    audit: Audit::new("close_restaurant_table", "restaurant_table", table_id),
                    events: vec![],
                })
            })
        },
    )
    .await
}

/// The session organization's tables by name, for any active member: every
/// role reads tables, as they read tills. A till reads only its own branch's,
/// the tables it can open an order at. `branch_id` narrows it to one
/// branch; closed tables are left out unless `include_closed`. Bounded at
/// 500 rows and unpaged (Proposed, 05 §2).
pub async fn list_restaurant_tables(
    pool: &PgPool,
    reader: ProductReader<'_>,
    branch_id: Option<Uuid>,
    include_closed: bool,
) -> Result<Vec<Value>, CommandError> {
    let (mut tx, till) = match reader {
        ProductReader::Member(signed_in) => (
            ReadTx::<Retail>::begin_member(pool, signed_in, None).await?,
            None,
        ),
        ProductReader::Terminal(cashier) => (
            ReadTx::<Retail>::begin_pos(pool, cashier, None).await?,
            Some(cashier.till_id()),
        ),
    };
    require_product_for_read(&mut tx, Product::Restaurant).await?;
    let rows: Vec<(String,)> = tx
        .fetch_all(
            sqlx::query_as(concat!(
                table_json!(),
                " WHERE ($1::uuid IS NULL OR t.branch_ref = $1) \
                   AND ($2 OR t.status = 'active') \
                   AND ($4::uuid IS NULL OR t.branch_ref = \
                        (SELECT branch_ref FROM retail.tills WHERE id = $4)) \
                  ORDER BY lower(t.name), t.id LIMIT $3"
            ))
            .bind(branch_id)
            .bind(include_closed)
            .bind(LIST_LIMIT)
            .bind(till),
        )
        .await?;
    tx.finish().await?;
    rows.iter()
        .map(|(text,)| parse(text).map_err(CommandError::Database))
        .collect()
}
