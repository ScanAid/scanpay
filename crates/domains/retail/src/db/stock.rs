//! Stock (POS-13; decided by Mwapsam 21 Dec 2026): tracking a product from
//! an opening count, receiving, adjusting, and the movements sales and
//! returns write in their own transactions.
//!
//! Each branch has its own level and history (U6 as amended; decided by
//! Mwapsam 1 Jan 2027: each branch must be accountable on its own). A sale or
//! bill takes from the branch of its till session and a return puts back in
//! its sale's. By hand, a till works on its own branch, and a member names one
//! unless the business has only one.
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

use super::product::{AS_OF, ProductEditor, ProductReader, READ, read_product};
use crate::domain::stock::{RecordedMovement, StockRefusal, changed_since, opening_count};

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
               'branch_id', m.branch_ref, \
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

/// The branch stock is kept in, for a till (`$1`) or a member (none) who names
/// one (`$2`) or doesn't: the till's own, whatever it is named; the active
/// branch named; or every active one, which is an answer only when it is the
/// only one ([`one_branch`]).
pub(super) const STOCK_BRANCH: &str = "SELECT b.id FROM shared.branch_v1 b \
     WHERE CASE WHEN $1::uuid IS NOT NULL \
                THEN b.id = (SELECT t.branch_ref FROM retail.tills t WHERE t.id = $1) \
                     AND ($2::uuid IS NULL OR b.id = $2) \
                ELSE b.status = 'active' AND ($2::uuid IS NULL OR b.id = $2) END \
     ORDER BY b.id LIMIT 2";

/// The one branch of [`STOCK_BRANCH`]'s answer: `branch_not_found` (also a
/// closed one, another organization's, or any but its own at a till), or
/// `branch_required` when a member of a business with several named none.
pub(super) fn one_branch(found: Vec<(Uuid,)>) -> Result<Uuid, &'static str> {
    match found[..] {
        [] => Err("branch_not_found"),
        [(branch,)] => Ok(branch),
        _ => Err("branch_required"),
    }
}

pub(super) async fn stock_branch(
    tx: &mut CommandTx<Retail>,
    till: Option<Uuid>,
    named: Option<Uuid>,
) -> Result<Result<Uuid, &'static str>, sqlx::Error> {
    let found = tx
        .fetch_all(sqlx::query_as(STOCK_BRANCH).bind(till).bind(named))
        .await?;
    Ok(one_branch(found))
}

/// A product's stock in a branch; without one, in the till's own or the
/// business's only one.
#[derive(Debug, Clone, Copy)]
pub struct StockOf {
    product: Uuid,
    branch: Option<Uuid>,
}

impl StockOf {
    /// As a command's fingerprint takes it; with no branch named, as it was
    /// before branches, so keys stored then still match.
    fn canonical(self) -> String {
        match self.branch {
            None => self.product.to_string(),
            Some(branch) => format!("{}\nbranch={branch}", self.product),
        }
    }
}

impl From<Uuid> for StockOf {
    fn from(product: Uuid) -> Self {
        Self {
            product,
            branch: None,
        }
    }
}

impl From<(Uuid, Option<Uuid>)> for StockOf {
    fn from((product, branch): (Uuid, Option<Uuid>)) -> Self {
        Self { product, branch }
    }
}

/// What moved the stock, in which branch, and who recorded it.
#[derive(Clone, Copy)]
struct Source<'a> {
    branch: Uuid,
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
                 WHERE branch_ref = $2 AND product_id = ANY($1) AND tracked \
                 ORDER BY product_id FOR UPDATE",
            )
            .bind(&products)
            .bind(source.branch),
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
             WHERE l.product_id = x.product AND l.branch_ref = $3",
        )
        .bind(&products)
        .bind(&units)
        .bind(source.branch),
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
               recorded_at, bill_id, branch_ref) \
             SELECT x.id, l.organization_id, l.product_id, l.last_seq, $4, x.units, l.on_hand, \
                    $5, $6, $7, $8, clock_timestamp(), $9, l.branch_ref \
             FROM unnest($1::uuid[], $2::uuid[], $3::bigint[]) AS x(id, product, units) \
             JOIN retail.stock_levels l ON l.product_id = x.product AND l.branch_ref = $10",
        )
        .bind(&ids)
        .bind(products)
        .bind(units)
        .bind(source.kind)
        .bind(source.sale_id)
        .bind(source.return_id)
        .bind(source.reason)
        .bind(source.user_id)
        .bind(source.bill_id)
        .bind(source.branch),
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

/// Whether a sale made at `made_at_ms` at `till` may already be in its
/// branch's stock count of a product: one of `products` is tracked and its latest opening count was
/// recorded after the sale was made. Locks those levels first (in product
/// order), so a recount that commits at the same time is seen, not missed.
/// The count's time is when it was recorded, not when the shelf was counted,
/// so "after" means "possibly covered": a person decides (V17).
pub(super) async fn count_unclear(
    tx: &mut CommandTx<Retail>,
    till: Uuid,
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
             WHERE s.product_id = ANY($1) \
               AND s.branch_ref = (SELECT branch_ref FROM retail.tills WHERE id = $2) \
             ORDER BY s.product_id FOR UPDATE",
        )
        .bind(products)
        .bind(till),
    )
    .await?;
    tx.fetch_scalar(
        sqlx::query_scalar(
            "SELECT EXISTS ( \
               SELECT 1 FROM retail.stock_levels s \
               JOIN retail.stock_movements m \
                 ON m.organization_id = s.organization_id AND m.product_id = s.product_id \
                AND m.branch_ref = s.branch_ref AND m.kind = 'opening_count' \
                AND m.seq = (SELECT max(x.seq) FROM retail.stock_movements x \
                             WHERE x.organization_id = s.organization_id \
                               AND x.product_id = s.product_id \
                               AND x.branch_ref = s.branch_ref AND x.kind = 'opening_count') \
               WHERE s.product_id = ANY($1) AND s.tracked \
                 AND s.branch_ref = (SELECT branch_ref FROM retail.tills WHERE id = $3) \
                 AND m.recorded_at > to_timestamp($2::double precision / 1000.0))",
        )
        .bind(products)
        .bind(made_at_ms)
        .bind(till),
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
    let branch: Uuid = tx
        .fetch_scalar(
            sqlx::query_scalar(
                "SELECT t.branch_ref FROM retail.pos_sales s \
                 JOIN retail.till_sessions t \
                   ON t.organization_id = s.organization_id AND t.id = s.till_session_id \
                 WHERE s.id = $1",
            )
            .bind(sale_id),
        )
        .await?;
    // Lock the sale's levels first, in product order, so the tracked flag and
    // the latest opening count read below cannot change under this sale (a
    // recount that commits first is seen; one that comes later waits).
    tx.execute(
        sqlx::query(
            "SELECT s.product_id FROM retail.stock_levels s \
             WHERE s.product_id IN (SELECT l.product_ref FROM retail.sale_lines l \
                                    WHERE l.sale_id = $1) \
               AND s.branch_ref = $2 \
             ORDER BY s.product_id FOR UPDATE",
        )
        .bind(sale_id)
        .bind(branch),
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
                                             AND s.branch_ref = $3 \
                   WHERE l.sale_id = $1 GROUP BY l.organization_id, l.product_ref \
                 ), covered AS ( \
                   SELECT sold.organization_id, sold.product_id, sold.units, \
                          o.made_at, m.recorded_at AS counted_at \
                   FROM sold \
                   JOIN retail.offline_sales o ON o.organization_id = sold.organization_id \
                                              AND o.sale_id = $1 \
                   JOIN retail.stock_movements m \
                     ON m.organization_id = sold.organization_id \
                    AND m.product_id = sold.product_id AND m.branch_ref = $3 \
                    AND m.kind = 'opening_count' \
                    AND m.seq = (SELECT max(x.seq) FROM retail.stock_movements x \
                                 WHERE x.organization_id = sold.organization_id \
                                   AND x.product_id = sold.product_id \
                                   AND x.branch_ref = $3 \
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
            .bind(skip_covered_by)
            .bind(branch),
        )
        .await?;
    if !sold.is_empty() {
        let source = Source {
            branch,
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

/// The branch a bill was paid in: its till session's.
async fn bill_branch(tx: &mut CommandTx<Retail>, bill: Uuid) -> Result<Uuid, sqlx::Error> {
    tx.fetch_scalar(
        sqlx::query_scalar(
            "SELECT t.branch_ref FROM retail.restaurant_bills b \
             JOIN retail.till_sessions t \
               ON t.organization_id = b.organization_id AND t.id = b.till_session_id \
             WHERE b.id = $1",
        )
        .bind(bill),
    )
    .await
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
            branch: bill_branch(tx, bill_id).await?,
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
            branch: bill_branch(tx, bill_id).await?,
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

/// Puts a return's restocked lines back in stock in `branch`, which sold them
/// (decided by Mwapsam 1 Jan 2027), in the transaction that records it.
pub(super) async fn put_back_returned(
    tx: &mut CommandTx<Retail>,
    return_id: Uuid,
    branch: Uuid,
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
            branch,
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
/// not stored), in one branch ([`StockOf`]). Stored refusals:
/// `branch_not_found`, `branch_required`, `product_not_found` (also another
/// organization's) and `stock_already_tracked`. Starting again after a stop
/// takes a new count, and the movement holds the difference. A member's own
/// token or a till session (slice 2e). Returns the product.
pub async fn start_stock_tracking(
    pool: &PgPool,
    editor: impl Into<ProductEditor<'_>>,
    key: IdempotencyKey,
    correlation_id: &str,
    stock: impl Into<StockOf>,
    count: i64,
) -> Result<Completed, CommandError> {
    let stock = stock.into();
    let product_id = stock.product;
    let count = opening_count(count).map_err(|e| CommandError::Refused(e.code()))?;
    let command = Command::new(
        "start_stock_tracking",
        key,
        Fingerprint::new(1, format!("{}\n{count}", stock.canonical()).as_bytes()),
        correlation_id,
    )
    .sensitive();
    let editor = editor.into();
    let (user_id, till) = (editor.user_id(), editor.till_id());
    editor
        .run(pool, MANAGE, command, move |tx: &mut CommandTx<Retail>| {
            Box::pin(async move {
                let branch = match stock_branch(tx, till, stock.branch).await? {
                    Ok(branch) => branch,
                    Err(code) => return refuse(code),
                };
                if read_product(tx, product_id, None).await?.is_none() {
                    return refuse("product_not_found");
                }
                lock_first_count(tx, product_id).await?;
                // The first count makes the level; two at once wait on its
                // key, and the later one finds it tracked.
                let made = tx
                    .execute(
                        sqlx::query(
                            "INSERT INTO retail.stock_levels \
                             (organization_id, product_id, tracked, on_hand, last_seq, updated_at, \
                              branch_ref) \
                             VALUES ($1, $2, true, $3, 1, clock_timestamp(), $4) \
                             ON CONFLICT (organization_id, product_id, branch_ref) DO NOTHING",
                        )
                        .bind(tx.organization_id().as_uuid())
                        .bind(product_id)
                        .bind(count)
                        .bind(branch),
                    )
                    .await?;
                let changed = if made == 1 {
                    count
                } else {
                    let (tracked, on_hand): (bool, i64) = tx
                        .fetch_optional(
                            sqlx::query_as(
                                "SELECT tracked, on_hand FROM retail.stock_levels \
                                 WHERE product_id = $1 AND branch_ref = $2 FOR UPDATE",
                            )
                            .bind(product_id)
                            .bind(branch),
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
                                 updated_at = clock_timestamp() \
                             WHERE product_id = $1 AND branch_ref = $3",
                        )
                        .bind(product_id)
                        .bind(count)
                        .bind(branch),
                    )
                    .await?;
                    count - on_hand
                };
                let source = Source {
                    branch,
                    kind: "opening_count",
                    sale_id: None,
                    return_id: None,
                    bill_id: None,
                    reason: None,
                    user_id,
                };
                write_movements(tx, source, &[product_id], &[changed]).await?;
                Ok(Decision::Commit {
                    result: json!(read_product(tx, product_id, Some(branch)).await?),
                    audit: Audit::new("start_stock_tracking", "product", product_id),
                    events: vec![],
                })
            })
        })
        .await
}

/// `stop_stock_tracking`: permission `stock.manage`, sensitive. Sales and
/// returns no longer move the product; its movements are kept. Stored
/// refusals: `branch_not_found`, `branch_required`, `product_not_found`,
/// `stock_not_tracked`. Returns the product.
pub async fn stop_stock_tracking(
    pool: &PgPool,
    signed_in: &SignedIn,
    key: IdempotencyKey,
    correlation_id: &str,
    stock: impl Into<StockOf>,
) -> Result<Completed, CommandError> {
    let stock = stock.into();
    let product_id = stock.product;
    // With no branch named, as before branches, so stored keys still match.
    let canonical = match stock.branch {
        None => product_id.as_bytes().to_vec(),
        Some(_) => stock.canonical().into_bytes(),
    };
    let command = Command::new(
        "stop_stock_tracking",
        key,
        Fingerprint::new(1, &canonical),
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
                let branch = match stock_branch(tx, None, stock.branch).await? {
                    Ok(branch) => branch,
                    Err(code) => return refuse(code),
                };
                if read_product(tx, product_id, None).await?.is_none() {
                    return refuse("product_not_found");
                }
                let stopped = tx
                    .execute(
                        sqlx::query(
                            "UPDATE retail.stock_levels \
                             SET tracked = false, updated_at = clock_timestamp() \
                             WHERE product_id = $1 AND branch_ref = $2 AND tracked",
                        )
                        .bind(product_id)
                        .bind(branch),
                    )
                    .await?;
                if stopped == 0 {
                    return refuse("stock_not_tracked");
                }
                Ok(Decision::Commit {
                    result: json!(read_product(tx, product_id, Some(branch)).await?),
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
/// level may go below zero. Stored refusals: `branch_not_found`,
/// `branch_required`, `product_not_found`, `stock_not_tracked`. Returns the movement.
pub async fn record_stock_movement(
    pool: &PgPool,
    signed_in: &SignedIn,
    key: IdempotencyKey,
    correlation_id: &str,
    stock: impl Into<StockOf>,
    movement: &RecordedMovement,
) -> Result<Completed, CommandError> {
    let stock = stock.into();
    let product_id = stock.product;
    let canonical = json!([
        stock.canonical(),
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
                let branch = match stock_branch(tx, None, stock.branch).await? {
                    Ok(branch) => branch,
                    Err(code) => return refuse(code),
                };
                if read_product(tx, product_id, None).await?.is_none() {
                    return refuse("product_not_found");
                }
                let source = Source {
                    branch,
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

/// A product's movements in one branch ([`StockOf`]), before `before`, at most `limit` (the caller
/// bounds it), kept ones included after tracking stops. Permission
/// `sale.read`; `branch_not_found`, `branch_required`, and `product_not_found`,
/// also for another organization's.
pub async fn list_stock_movements(
    pool: &PgPool,
    signed_in: &SignedIn,
    stock: impl Into<StockOf>,
    before: Option<i64>,
    limit: u16,
) -> Result<StockMovementPage, CommandError> {
    let mut tx = ReadTx::<Retail>::begin_member(pool, signed_in, Some(READ_HISTORY)).await?;
    let StockOf {
        product: product_id,
        branch,
    } = stock.into();
    let found = tx
        .fetch_all(sqlx::query_as(STOCK_BRANCH).bind(None::<Uuid>).bind(branch))
        .await?;
    let branch = one_branch(found).map_err(CommandError::Refused)?;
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
                "WHERE m.product_id = $1 AND m.branch_ref = $4 \
                   AND ($2::bigint IS NULL OR m.seq < $2) \
                 ORDER BY m.seq DESC LIMIT $3"
            ))
            .bind(product_id)
            .bind(before)
            .bind(i64::from(limit) + 1)
            .bind(branch),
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

/// A product's stock in one branch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, sqlx::FromRow)]
pub struct StockLevel {
    pub product_id: Uuid,
    pub branch_id: Uuid,
    pub tracked: bool,
    /// `None` once tracking stopped; below zero when more was sold than
    /// counted.
    pub on_hand: Option<i64>,
    pub updated_at: String,
}

/// Which levels a list gives.
#[derive(Debug, Clone, Default)]
pub struct StockFilter {
    branch: Option<Uuid>,
    changed_since: Option<Since>,
}

/// An `as_of`, `<instant>.<branch>` or `<instant>.all`: when levels were read,
/// and whose. What changed since says nothing about a branch not read then.
#[derive(Debug, Clone)]
struct Since {
    instant: String,
    /// None: every branch.
    branch: Option<Uuid>,
}

impl Since {
    fn parse(text: &str) -> Result<Self, StockRefusal> {
        let invalid = StockRefusal::ChangedSinceInvalid;
        let (instant, scope) = text.rsplit_once('.').ok_or(invalid)?;
        changed_since(instant)?;
        let branch = match scope {
            "all" => None,
            branch => Some(branch.parse().map_err(|_| invalid)?),
        };
        Ok(Self {
            instant: instant.to_owned(),
            branch,
        })
    }
}

impl StockFilter {
    /// `changed_since` is an `as_of` the list returned
    /// (`changed_since_invalid`).
    pub fn parse(branch: Option<Uuid>, since: Option<&str>) -> Result<Self, StockRefusal> {
        Ok(Self {
            branch,
            changed_since: since.map(Since::parse).transpose()?,
        })
    }
}

/// Where a page of levels ended: its last product and branch, written
/// `<product>.<branch>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LevelCursor {
    product: Uuid,
    branch: Uuid,
}

impl std::str::FromStr for LevelCursor {
    type Err = uuid::Error;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let (product, branch) = text.split_once('.').unwrap_or((text, ""));
        Ok(Self {
            product: product.parse()?,
            branch: branch.parse()?,
        })
    }
}

/// One page of stock levels.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StockLevelPage {
    pub levels: Vec<StockLevel>,
    /// Send the first page's back as `changed_since` to read only what moved
    /// after it, in the same branch.
    pub as_of: String,
    /// Pass it as `after` for the next page.
    pub next_cursor: Option<String>,
}

/// `list_stock_levels` (`GET /v1/stock`; decided by Mwapsam 1 Jan 2027):
/// permission `catalogue.read`, every role, by product then branch. A till
/// gets its own branch's levels (`branch_not_found` for any other); a member
/// one branch's, or every branch's. Tracked levels only, and with
/// `changed_since` also those whose tracking stopped since; refused
/// `full_read_needed` when it was read for another branch (a till moved
/// since, say), whose levels the reader never had. A total from
/// before branches belongs to none and is never listed.
pub async fn list_stock_levels(
    pool: &PgPool,
    reader: ProductReader<'_>,
    filter: &StockFilter,
    after: Option<LevelCursor>,
    limit: u16,
) -> Result<StockLevelPage, CommandError> {
    let mut tx = match reader {
        ProductReader::Member(signed_in) => {
            ReadTx::<Retail>::begin_member(pool, signed_in, Some(READ)).await?
        }
        ProductReader::Terminal(cashier) => {
            ReadTx::<Retail>::begin_pos(pool, cashier, Some(READ)).await?
        }
    };
    let instant: String = tx.fetch_scalar(sqlx::query_scalar(AS_OF)).await?;
    let till = reader.till_id();
    let branch = if till.is_some() || filter.branch.is_some() {
        let found = tx
            .fetch_all(sqlx::query_as(STOCK_BRANCH).bind(till).bind(filter.branch))
            .await?;
        Some(one_branch(found).map_err(CommandError::Refused)?)
    } else {
        None
    };
    if let Some(Since {
        branch: Some(read), ..
    }) = filter.changed_since
        && branch != Some(read)
    {
        return Err(CommandError::Refused("full_read_needed"));
    }
    let scope = branch.map_or_else(|| "all".to_owned(), |branch| branch.to_string());
    let as_of = format!("{instant}.{scope}");
    let mut levels: Vec<StockLevel> = tx
        .fetch_all(
            sqlx::query_as(
                "SELECT l.product_id, l.branch_ref AS branch_id, l.tracked, \
                        CASE WHEN l.tracked THEN l.on_hand END AS on_hand, \
                        to_char(l.updated_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"') \
                            AS updated_at \
                 FROM retail.stock_levels l \
                 WHERE l.branch_ref IS NOT NULL AND ($1::uuid IS NULL OR l.branch_ref = $1) \
                   AND CASE WHEN $2::text IS NULL THEN l.tracked \
                            ELSE l.updated_at >= $2::timestamptz END \
                   AND ($3::uuid IS NULL OR (l.product_id, l.branch_ref) > ($3, $4)) \
                 ORDER BY l.product_id, l.branch_ref LIMIT $5",
            )
            .bind(branch)
            .bind(filter.changed_since.as_ref().map(|s| &s.instant))
            .bind(after.map(|a| a.product))
            .bind(after.map(|a| a.branch))
            .bind(i64::from(limit) + 1),
        )
        .await?;
    tx.finish().await?;
    let more = levels.len() > usize::from(limit);
    levels.truncate(usize::from(limit));
    let next_cursor = levels
        .last()
        .filter(|_| more)
        .map(|l| format!("{}.{}", l.product_id, l.branch_id));
    Ok(StockLevelPage {
        levels,
        as_of,
        next_cursor,
    })
}
