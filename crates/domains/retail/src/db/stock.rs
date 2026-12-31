//! Stock (POS-13; decided by Mwapsam 21 Dec 2026): tracking a product from
//! an opening count, receiving, adjusting, and the movements sales and
//! returns write in their own transactions.
//!
//! Every change goes through [`apply`] or [`write_movements`]: the level
//! steps first, then its movement, and the tables refuse any other order.
//! Lock order: stock levels come last, after a sale's or return's own locks,
//! and always by product id, so two tills selling the same products never
//! wait on each other in a circle.

use scanpay_tx::{
    Audit, Command, CommandError, CommandTx, Completed, Decision, Fingerprint, ReadTx, SignedIn,
    domain::Retail,
};
use scanpay_types::{IdempotencyKey, new_id};
use serde::Serialize;
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use super::product::{ProductEditor, read_product};
use crate::domain::stock::{RecordedMovement, opening_count};

/// DEC-31 (extended 21 Dec 2026): Owner and Manager change stock.
const MANAGE: &str = "stock.manage";
/// The history names sales and staff, so it is read as sales are. The level
/// itself is on the product, for every role.
const READ_HISTORY: &str = "sale.read";

macro_rules! movement_json {
    ($rest:literal) => {
        concat!(
            "SELECT json_build_object( \
               'movement_id', m.id, \
               'product_id', m.product_id, \
               'seq', m.seq, \
               'kind', m.kind, \
               'quantity', m.quantity, \
               'on_hand', m.on_hand_after, \
               'sale_id', m.sale_id, \
               'return_id', m.return_id, \
               'reason', m.reason, \
               'recorded_by_user_id', m.recorded_by_user_id, \
               'recorded_at', to_char(m.recorded_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"') \
             )::text \
             FROM retail.stock_movements m ",
            $rest
        )
    };
}

fn parse(text: &str) -> Result<Value, sqlx::Error> {
    serde_json::from_str(text).map_err(|e| sqlx::Error::Decode(Box::new(e)))
}

fn refuse(code: &'static str) -> Result<Decision, sqlx::Error> {
    Ok(Decision::Refuse { code })
}

/// What moved the stock, and who recorded it.
#[derive(Clone, Copy)]
struct Source<'a> {
    kind: &'static str,
    sale_id: Option<Uuid>,
    return_id: Option<Uuid>,
    bill_id: Option<Uuid>,
    reason: Option<&'a str>,
    user_id: Uuid,
}

/// Moves each tracked product of `moves` (each product once) by its units:
/// the new movements' ids. Products that aren't tracked are left out.
async fn apply(
    tx: &mut CommandTx<Retail>,
    source: Source<'_>,
    moves: &[(Uuid, i64)],
) -> Result<Vec<Uuid>, sqlx::Error> {
    let products: Vec<Uuid> = moves.iter().map(|m| m.0).collect();
    let locked: Vec<(Uuid,)> = tx
        .fetch_all(
            sqlx::query_as(
                "SELECT product_id FROM retail.stock_levels \
                 WHERE product_id = ANY($1) AND tracked ORDER BY product_id FOR UPDATE",
            )
            .bind(&products),
        )
        .await?;
    if locked.is_empty() {
        return Ok(vec![]);
    }
    let (products, units): (Vec<Uuid>, Vec<i64>) = moves
        .iter()
        .filter(|m| locked.contains(&(m.0,)))
        .copied()
        .unzip();
    tx.execute(
        sqlx::query(
            "UPDATE retail.stock_levels l \
             SET on_hand = l.on_hand + x.units, last_seq = l.last_seq + 1, \
                 updated_at = clock_timestamp() \
             FROM unnest($1::uuid[], $2::bigint[]) AS x(product, units) \
             WHERE l.product_id = x.product",
        )
        .bind(&products)
        .bind(&units),
    )
    .await?;
    write_movements(tx, source, &products, &units).await
}

/// One movement for each product, at the step its level has just taken.
async fn write_movements(
    tx: &mut CommandTx<Retail>,
    source: Source<'_>,
    products: &[Uuid],
    units: &[i64],
) -> Result<Vec<Uuid>, sqlx::Error> {
    let ids: Vec<Uuid> = products.iter().map(|_| new_id()).collect();
    tx.execute(
        sqlx::query(
            "INSERT INTO retail.stock_movements (id, organization_id, product_id, seq, kind, \
               quantity, on_hand_after, sale_id, return_id, reason, recorded_by_user_id, \
               recorded_at, bill_id) \
             SELECT x.id, l.organization_id, l.product_id, l.last_seq, $4, x.units, l.on_hand, \
                    $5, $6, $7, $8, clock_timestamp(), $9 \
             FROM unnest($1::uuid[], $2::uuid[], $3::bigint[]) AS x(id, product, units) \
             JOIN retail.stock_levels l ON l.product_id = x.product",
        )
        .bind(&ids)
        .bind(products)
        .bind(units)
        .bind(source.kind)
        .bind(source.sale_id)
        .bind(source.return_id)
        .bind(source.reason)
        .bind(source.user_id)
        .bind(source.bill_id),
    )
    .await?;
    Ok(ids)
}

/// The lock a product's first opening count holds while it is written, and
/// that anything deciding whether a count covers a sale takes first, so a
/// count that is still being inserted (no level row yet to lock) is waited
/// for, not missed. Held to the end of the transaction. Taken after the till
/// and before the levels, which no other path takes it against.
pub(super) async fn lock_first_count(
    tx: &mut CommandTx<Retail>,
    product_id: Uuid,
) -> Result<(), sqlx::Error> {
    let organization = tx.organization_id().as_uuid();
    tx.execute(
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(format!("stock:{organization}:{product_id}")),
    )
    .await?;
    Ok(())
}

/// Whether a sale made at `made_at_ms` may already be in a product's stock
/// count: one of `products` is tracked and its latest opening count was
/// recorded after the sale was made. Locks those levels first (in product
/// order), so a recount that commits at the same time is seen, not missed.
/// The count's time is when it was recorded, not when the shelf was counted,
/// so "after" means "possibly covered": a person decides (V17).
pub(super) async fn count_unclear(
    tx: &mut CommandTx<Retail>,
    products: &[Uuid],
    made_at_ms: i64,
) -> Result<bool, sqlx::Error> {
    // A product's first count is still being inserted when no level row
    // exists to lock: its writer holds this lock until it commits.
    let mut sorted = products.to_vec();
    sorted.sort();
    sorted.dedup();
    for product in sorted {
        lock_first_count(tx, product).await?;
    }
    tx.execute(
        sqlx::query(
            "SELECT s.product_id FROM retail.stock_levels s \
             WHERE s.product_id = ANY($1) ORDER BY s.product_id FOR UPDATE",
        )
        .bind(products),
    )
    .await?;
    tx.fetch_scalar(
        sqlx::query_scalar(
            "SELECT EXISTS ( \
               SELECT 1 FROM retail.stock_levels s \
               JOIN retail.stock_movements m \
                 ON m.organization_id = s.organization_id AND m.product_id = s.product_id \
                AND m.kind = 'opening_count' \
                AND m.seq = (SELECT max(x.seq) FROM retail.stock_movements x \
                             WHERE x.organization_id = s.organization_id \
                               AND x.product_id = s.product_id AND x.kind = 'opening_count') \
               WHERE s.product_id = ANY($1) AND s.tracked \
                 AND m.recorded_at > to_timestamp($2::double precision / 1000.0))",
        )
        .bind(products)
        .bind(made_at_ms),
    )
    .await
}

/// Takes a sale's tracked products out of stock, in the transaction that has
/// just completed it. Never refuses: a level may go below zero.
/// `skip_covered_by` is the reviewer who said the products' latest opening
/// count already holds this offline sale: those units are not taken out
/// again, and who decided so is kept in `stock_skips`. With `None`, every
/// unit is taken out.
pub(super) async fn take_out_sold(
    tx: &mut CommandTx<Retail>,
    sale_id: Uuid,
    user_id: Uuid,
    skip_covered_by: Option<Uuid>,
) -> Result<(), sqlx::Error> {
    // Lock the sale's levels first, in product order, so the tracked flag and
    // the latest opening count read below cannot change under this sale (a
    // recount that commits first is seen; one that comes later waits).
    tx.execute(
        sqlx::query(
            "SELECT s.product_id FROM retail.stock_levels s \
             WHERE s.product_id IN (SELECT l.product_ref FROM retail.sale_lines l \
                                    WHERE l.sale_id = $1) \
             ORDER BY s.product_id FOR UPDATE",
        )
        .bind(sale_id),
    )
    .await?;
    // A reviewer may have said an offline sale made before a product's latest
    // opening count is already in that count: those units are not taken out
    // again, and the decision is kept in `stock_skips`. Every other unit is
    // taken out.
    let sold: Vec<(Uuid, i64)> = tx
        .fetch_all(
            sqlx::query_as(
                "WITH sold AS ( \
                   SELECT l.organization_id, l.product_ref AS product_id, \
                          sum(l.quantity)::bigint AS units \
                   FROM retail.sale_lines l \
                   JOIN retail.stock_levels s ON s.organization_id = l.organization_id \
                                             AND s.product_id = l.product_ref AND s.tracked \
                   WHERE l.sale_id = $1 GROUP BY l.organization_id, l.product_ref \
                 ), covered AS ( \
                   SELECT sold.organization_id, sold.product_id, sold.units, \
                          o.made_at, m.recorded_at AS counted_at \
                   FROM sold \
                   JOIN retail.offline_sales o ON o.organization_id = sold.organization_id \
                                              AND o.sale_id = $1 \
                   JOIN retail.stock_movements m \
                     ON m.organization_id = sold.organization_id \
                    AND m.product_id = sold.product_id AND m.kind = 'opening_count' \
                    AND m.seq = (SELECT max(x.seq) FROM retail.stock_movements x \
                                 WHERE x.organization_id = sold.organization_id \
                                   AND x.product_id = sold.product_id \
                                   AND x.kind = 'opening_count') \
                   WHERE m.recorded_at > o.made_at AND $2::uuid IS NOT NULL \
                 ), skipped AS ( \
                   INSERT INTO retail.stock_skips \
                     (organization_id, sale_id, product_id, quantity, made_at, counted_at, \
                      recorded_at, decided_by_user_id) \
                   SELECT organization_id, $1, product_id, units, made_at, counted_at, \
                          clock_timestamp(), $2 \
                   FROM covered RETURNING product_id \
                 ) \
                 SELECT product_id, -units FROM sold \
                 WHERE product_id NOT IN (SELECT product_id FROM skipped)",
            )
            .bind(sale_id)
            .bind(skip_covered_by),
        )
        .await?;
    if !sold.is_empty() {
        let source = Source {
            kind: "sale",
            sale_id: Some(sale_id),
            return_id: None,
            bill_id: None,
            reason: None,
            user_id,
        };
        apply(tx, source, &sold).await?;
    }
    Ok(())
}

/// Takes a paid Restaurant bill's tracked products out of stock (V5), in the
/// transaction that pays it: one `bill` movement a product, for the units of
/// its frozen lines. Products that aren't tracked are left out.
pub(super) async fn take_out_billed(
    tx: &mut CommandTx<Retail>,
    bill_id: Uuid,
    user_id: Uuid,
) -> Result<(), sqlx::Error> {
    let billed: Vec<(Uuid, i64)> = tx
        .fetch_all(
            sqlx::query_as(
                "SELECT product_ref, -sum(quantity)::bigint FROM retail.restaurant_bill_lines \
                 WHERE bill_id = $1 GROUP BY product_ref ORDER BY product_ref",
            )
            .bind(bill_id),
        )
        .await?;
    if !billed.is_empty() {
        let source = Source {
            kind: "bill",
            sale_id: None,
            return_id: None,
            bill_id: Some(bill_id),
            reason: None,
            user_id,
        };
        apply(tx, source, &billed).await?;
    }
    Ok(())
}

/// Takes a split order's live lines out of stock once, when its last part
/// (`bill_id`) is paid, in that transaction (V5).
pub(super) async fn take_out_split(
    tx: &mut CommandTx<Retail>,
    order_id: Uuid,
    bill_id: Uuid,
    user_id: Uuid,
) -> Result<(), sqlx::Error> {
    let organization = tx.organization_id().as_uuid();
    let billed: Vec<(Uuid, i64)> = tx
        .fetch_all(
            sqlx::query_as(
                "SELECT product_ref, -sum(quantity)::bigint \
                 FROM retail.restaurant_order_live_lines($1, $2) \
                 GROUP BY product_ref ORDER BY product_ref",
            )
            .bind(organization)
            .bind(order_id),
        )
        .await?;
    if !billed.is_empty() {
        let source = Source {
            kind: "bill",
            sale_id: None,
            return_id: None,
            bill_id: Some(bill_id),
            reason: None,
            user_id,
        };
        apply(tx, source, &billed).await?;
    }
    Ok(())
}

/// Puts a return's restocked lines back in stock, in the transaction that
/// records it.
pub(super) async fn put_back_returned(
    tx: &mut CommandTx<Retail>,
    return_id: Uuid,
    user_id: Uuid,
) -> Result<(), sqlx::Error> {
    let back: Vec<(Uuid, i64)> = tx
        .fetch_all(
            sqlx::query_as(
                "SELECT l.product_ref, sum(r.quantity)::bigint \
                 FROM retail.return_lines r \
                 JOIN retail.sale_lines l ON l.organization_id = r.organization_id \
                                         AND l.sale_id = r.sale_id AND l.line_no = r.line_no \
                 WHERE r.return_id = $1 AND r.restock GROUP BY l.product_ref",
            )
            .bind(return_id),
        )
        .await?;
    if !back.is_empty() {
        let source = Source {
            kind: "return",
            sale_id: None,
            return_id: Some(return_id),
            bill_id: None,
            reason: None,
            user_id,
        };
        apply(tx, source, &back).await?;
    }
    Ok(())
}

/// `start_stock_tracking`: permission `stock.manage`, sensitive. The product
/// is tracked from `count` units (0 to 1,000,000, else `quantity_invalid`,
/// not stored). Stored refusals: `product_not_found` (also another
/// organization's) and `stock_already_tracked`. Starting again after a stop
/// takes a new count, and the movement holds the difference. A member's own
/// token or a till session (slice 2e). Returns the product.
pub async fn start_stock_tracking(
    pool: &PgPool,
    editor: impl Into<ProductEditor<'_>>,
    key: IdempotencyKey,
    correlation_id: &str,
    product_id: Uuid,
    count: i64,
) -> Result<Completed, CommandError> {
    let count = opening_count(count).map_err(|e| CommandError::Refused(e.code()))?;
    let command = Command::new(
        "start_stock_tracking",
        key,
        Fingerprint::new(1, format!("{product_id}\n{count}").as_bytes()),
        correlation_id,
    )
    .sensitive();
    let editor = editor.into();
    let user_id = editor.user_id();
    editor
        .run(pool, MANAGE, command, move |tx: &mut CommandTx<Retail>| {
            Box::pin(async move {
                if read_product(tx, product_id).await?.is_none() {
                    return refuse("product_not_found");
                }
                lock_first_count(tx, product_id).await?;
                // The first count makes the level; two at once wait on its
                // key, and the later one finds it tracked.
                let made = tx
                    .execute(
                        sqlx::query(
                            "INSERT INTO retail.stock_levels \
                             (organization_id, product_id, tracked, on_hand, last_seq, updated_at) \
                             VALUES ($1, $2, true, $3, 1, clock_timestamp()) \
                             ON CONFLICT (organization_id, product_id) DO NOTHING",
                        )
                        .bind(tx.organization_id().as_uuid())
                        .bind(product_id)
                        .bind(count),
                    )
                    .await?;
                let changed = if made == 1 {
                    count
                } else {
                    let (tracked, on_hand): (bool, i64) = tx
                        .fetch_optional(
                            sqlx::query_as(
                                "SELECT tracked, on_hand FROM retail.stock_levels \
                                 WHERE product_id = $1 FOR UPDATE",
                            )
                            .bind(product_id),
                        )
                        .await?
                        .ok_or(sqlx::Error::RowNotFound)?;
                    if tracked {
                        return refuse("stock_already_tracked");
                    }
                    tx.execute(
                        sqlx::query(
                            "UPDATE retail.stock_levels \
                             SET tracked = true, on_hand = $2, last_seq = last_seq + 1, \
                                 updated_at = clock_timestamp() WHERE product_id = $1",
                        )
                        .bind(product_id)
                        .bind(count),
                    )
                    .await?;
                    count - on_hand
                };
                let source = Source {
                    kind: "opening_count",
                    sale_id: None,
                    return_id: None,
                    bill_id: None,
                    reason: None,
                    user_id,
                };
                write_movements(tx, source, &[product_id], &[changed]).await?;
                Ok(Decision::Commit {
                    result: json!(read_product(tx, product_id).await?),
                    audit: Audit::new("start_stock_tracking", "product", product_id),
                    events: vec![],
                })
            })
        })
        .await
}

/// `stop_stock_tracking`: permission `stock.manage`, sensitive. Sales and
/// returns no longer move the product; its movements are kept. Stored
/// refusals: `product_not_found`, `stock_not_tracked`. Returns the product.
pub async fn stop_stock_tracking(
    pool: &PgPool,
    signed_in: &SignedIn,
    key: IdempotencyKey,
    correlation_id: &str,
    product_id: Uuid,
) -> Result<Completed, CommandError> {
    let command = Command::new(
        "stop_stock_tracking",
        key,
        Fingerprint::new(1, product_id.as_bytes()),
        correlation_id,
    )
    .sensitive();
    CommandTx::run_member(
        pool,
        signed_in,
        MANAGE,
        command,
        move |tx: &mut CommandTx<Retail>| {
            Box::pin(async move {
                if read_product(tx, product_id).await?.is_none() {
                    return refuse("product_not_found");
                }
                let stopped = tx
                    .execute(
                        sqlx::query(
                            "UPDATE retail.stock_levels \
                             SET tracked = false, updated_at = clock_timestamp() \
                             WHERE product_id = $1 AND tracked",
                        )
                        .bind(product_id),
                    )
                    .await?;
                if stopped == 0 {
                    return refuse("stock_not_tracked");
                }
                Ok(Decision::Commit {
                    result: json!(read_product(tx, product_id).await?),
                    audit: Audit::new("stop_stock_tracking", "product", product_id),
                    events: vec![],
                })
            })
        },
    )
    .await
}

/// `record_stock_movement`: goods received, or an adjustment with its
/// reason; permission `stock.manage`, sensitive, the reason audited. The
/// level may go below zero. Stored refusals: `product_not_found`,
/// `stock_not_tracked`. Returns the movement.
pub async fn record_stock_movement(
    pool: &PgPool,
    signed_in: &SignedIn,
    key: IdempotencyKey,
    correlation_id: &str,
    product_id: Uuid,
    movement: &RecordedMovement,
) -> Result<Completed, CommandError> {
    let canonical = json!([
        product_id,
        movement.kind.as_str(),
        movement.quantity,
        movement.reason
    ])
    .to_string();
    let command = Command::new(
        "record_stock_movement",
        key,
        Fingerprint::new(1, canonical.as_bytes()),
        correlation_id,
    )
    .sensitive();
    let user_id = signed_in.user_id();
    CommandTx::run_member(
        pool,
        signed_in,
        MANAGE,
        command,
        |tx: &mut CommandTx<Retail>| {
            let movement = movement.clone();
            Box::pin(async move {
                if read_product(tx, product_id).await?.is_none() {
                    return refuse("product_not_found");
                }
                let source = Source {
                    kind: movement.kind.as_str(),
                    sale_id: None,
                    return_id: None,
                    bill_id: None,
                    reason: movement.reason.as_deref(),
                    user_id,
                };
                let written = apply(tx, source, &[(product_id, movement.quantity)]).await?;
                let Some(&id) = written.first() else {
                    return refuse("stock_not_tracked");
                };
                let text: String = tx
                    .fetch_scalar(sqlx::query_scalar(movement_json!("WHERE m.id = $1")).bind(id))
                    .await?;
                let mut audit = Audit::new("record_stock_movement", "stock_movement", id);
                if let Some(reason) = movement.reason {
                    audit = audit.reason(reason);
                }
                Ok(Decision::Commit {
                    result: parse(&text)?,
                    audit,
                    events: vec![],
                })
            })
        },
    )
    .await
}

/// One page of a product's movements, newest first.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct StockMovementPage {
    pub movements: Vec<Value>,
    /// The last movement's `seq` when more follow; pass it as `before`.
    pub next_cursor: Option<i64>,
}

/// A product's movements before `before`, at most `limit` (the caller
/// bounds it), kept ones included after tracking stops. Permission
/// `sale.read`; `product_not_found`, also for another organization's.
pub async fn list_stock_movements(
    pool: &PgPool,
    signed_in: &SignedIn,
    product_id: Uuid,
    before: Option<i64>,
    limit: u16,
) -> Result<StockMovementPage, CommandError> {
    let mut tx = ReadTx::<Retail>::begin_member(pool, signed_in, Some(READ_HISTORY)).await?;
    let known: bool = tx
        .fetch_scalar(
            sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM retail.products WHERE id = $1)")
                .bind(product_id),
        )
        .await?;
    if !known {
        return Err(CommandError::Refused("product_not_found"));
    }
    let rows: Vec<(String,)> = tx
        .fetch_all(
            sqlx::query_as(movement_json!(
                "WHERE m.product_id = $1 AND ($2::bigint IS NULL OR m.seq < $2) \
                 ORDER BY m.seq DESC LIMIT $3"
            ))
            .bind(product_id)
            .bind(before)
            .bind(i64::from(limit) + 1),
        )
        .await?;
    tx.finish().await?;
    let more = rows.len() > usize::from(limit);
    let movements = rows
        .iter()
        .take(usize::from(limit))
        .map(|(text,)| parse(text))
        .collect::<Result<Vec<_>, _>>()?;
    let next_cursor = more
        .then(|| movements.last().and_then(|m| m["seq"].as_i64()))
        .flatten();
    Ok(StockMovementPage {
        movements,
        next_cursor,
    })
}
