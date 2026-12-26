//! Restaurant open orders (04 §8.4; V5, decided by Mwapsam 26 Dec 2026): an
//! order is the work, a bill (a later slice) is the money. A cashier opens an
//! order at their till, in its open till session, at one table or none; any
//! cashier at that till adds lines, changes quantities and removes lines; the
//! opener cancels it with a reason. Lines are only ever added to as records
//! (R3): each change is a new record and the order shows the latest state of
//! each line. Every command first checks the organization runs Restaurant
//! (POS-26). Cancelling by a Manager or Owner and editing through a member
//! token are a later slice.
//!
//! Lock order (TX-6): the till session, then the order, then (for an order
//! at a table) never the table again: the table is locked first, only to open.

use scanpay_tx::{
    Audit, Cashier, Command, CommandError, CommandTx, Completed, Decision, Fingerprint, ReadTx,
    domain::Retail,
};
use scanpay_types::{IdempotencyKey, Product};
use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

use super::organization_product::{require_product, require_product_for_read};
use crate::domain::restaurant_order::{
    OrderRefusal, OrderStatus, cancel_reason, check_may_cancel, check_open, check_order_id,
    check_quantity, check_room_for_a_line,
};

const CREATE: &str = "sale.create";

/// The highest line number an order ever uses. Removed lines keep their
/// numbers, so an order with a lot of churn can reach it before it has 200
/// lines at once.
const LAST_LINE_NO: i16 = 1000;

/// The latest record of each line, without the removed ones.
macro_rules! active_lines {
    () => {
        "(SELECT DISTINCT ON (line_no) * FROM retail.restaurant_order_lines \
           WHERE organization_id = o.organization_id AND order_id = o.id \
           ORDER BY line_no, seq DESC) l"
    };
}

/// One order as the API shows it; `$1` is the order id.
macro_rules! order_json {
    () => {
        concat!(
            "SELECT json_build_object( \
               'order_id', o.id, \
               'status', o.status, \
               'call_number', o.call_number, \
               'table_id', o.table_id, \
               'till_session_id', o.till_session_id, \
               'currency', ts.currency::text, \
               'cancel_reason', o.cancel_reason, \
               'version', o.version, \
               'created_at', to_char(o.created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'), \
               'lines', COALESCE((SELECT json_agg(json_build_object( \
                           'line_no', l.line_no, \
                           'product_id', l.product_ref, \
                           'product_name', l.product_name, \
                           'unit_price_minor', l.unit_price_minor, \
                           'quantity', l.quantity) ORDER BY l.line_no) \
                         FROM ",
            active_lines!(),
            " WHERE l.action <> 'remove'), '[]'::json), \
               'total_minor', COALESCE((SELECT sum(l.unit_price_minor * l.quantity)::bigint \
                         FROM ",
            active_lines!(),
            " WHERE l.action <> 'remove'), 0) \
             )::text \
             FROM retail.restaurant_orders o \
             JOIN retail.till_sessions ts \
               ON ts.id = o.till_session_id AND ts.organization_id = o.organization_id \
             WHERE o.id = $1"
        )
    };
}

fn parse(text: &str) -> Result<Value, sqlx::Error> {
    serde_json::from_str(text).map_err(|e| sqlx::Error::Decode(Box::new(e)))
}

fn refuse(code: &'static str) -> Result<Decision, sqlx::Error> {
    Ok(Decision::Refuse { code })
}

fn refused(refusal: OrderRefusal) -> CommandError {
    CommandError::Refused(refusal.code())
}

async fn shown(tx: &mut CommandTx<Retail>, order: Uuid) -> Result<Value, sqlx::Error> {
    let text: String = tx
        .fetch_scalar(sqlx::query_scalar(order_json!()).bind(order))
        .await?;
    parse(&text)
}

/// Locks the order at this till (`order_not_found` for another till's or
/// another organization's) and says who opened it and whether it is open.
struct LockedOrder {
    status: OrderStatus,
    opener: Uuid,
    session_currency: String,
}

async fn lock_order(
    tx: &mut CommandTx<Retail>,
    till: Uuid,
    order: Uuid,
) -> Result<Option<LockedOrder>, sqlx::Error> {
    let row: Option<(String, Uuid, String)> = tx
        .fetch_optional(
            sqlx::query_as(
                "SELECT o.status, o.created_by_user_id, ts.currency::text \
                 FROM retail.restaurant_orders o \
                 JOIN retail.till_sessions ts \
                   ON ts.id = o.till_session_id AND ts.organization_id = o.organization_id \
                 WHERE o.id = $1 AND ts.till_id = $2 FOR UPDATE OF o",
            )
            .bind(order)
            .bind(till),
        )
        .await?;
    let Some((status, opener, session_currency)) = row else {
        return Ok(None);
    };
    let status = OrderStatus::parse(&status)
        .map_err(|_| sqlx::Error::Protocol("an order has an unknown status".into()))?;
    Ok(Some(LockedOrder {
        status,
        opener,
        session_currency,
    }))
}

/// Locks the order and says it is open, or the refusal to store.
async fn lock_open_order(
    tx: &mut CommandTx<Retail>,
    till: Uuid,
    order: Uuid,
) -> Result<Result<LockedOrder, &'static str>, sqlx::Error> {
    let Some(locked) = lock_order(tx, till, order).await? else {
        return Ok(Err("order_not_found"));
    };
    if let Err(refusal) = check_open(locked.status) {
        return Ok(Err(refusal.code()));
    }
    Ok(Ok(locked))
}

/// The latest record of a line that has not been removed.
struct LineNow {
    product_ref: Uuid,
    product_name: String,
    unit_price_minor: i64,
}

async fn line_now(
    tx: &mut CommandTx<Retail>,
    order: Uuid,
    line_no: i16,
) -> Result<Option<LineNow>, sqlx::Error> {
    let row: Option<(Uuid, String, i64, String)> = tx
        .fetch_optional(
            sqlx::query_as(
                "SELECT product_ref, product_name, unit_price_minor, action \
                 FROM retail.restaurant_order_lines \
                 WHERE order_id = $1 AND line_no = $2 ORDER BY seq DESC LIMIT 1",
            )
            .bind(order)
            .bind(line_no),
        )
        .await?;
    Ok(row.filter(|(_, _, _, action)| action != "remove").map(
        |(product_ref, product_name, unit_price_minor, _)| LineNow {
            product_ref,
            product_name,
            unit_price_minor,
        },
    ))
}

/// Who is acting, copied out of the cashier so a handler owns it.
#[derive(Clone, Copy)]
struct Actor {
    user: Uuid,
    device: Uuid,
    session: Uuid,
}

impl Actor {
    fn of(cashier: &Cashier) -> Self {
        Self {
            user: cashier.user_id(),
            device: cashier.device_id(),
            session: cashier.cashier_session_id(),
        }
    }
}

struct NextRecord {
    seq: i32,
    line_no: i16,
    active: i64,
}

async fn next_record(tx: &mut CommandTx<Retail>, order: Uuid) -> Result<NextRecord, sqlx::Error> {
    let (seq, line_no, active): (i32, i16, i64) = tx
        .fetch_optional(
            sqlx::query_as(
                "SELECT (COALESCE(max(seq), 0) + 1)::int, \
                        (COALESCE(max(line_no), 0) + 1)::smallint, \
                        (SELECT count(*) FROM (SELECT DISTINCT ON (line_no) action \
                            FROM retail.restaurant_order_lines WHERE order_id = $1 \
                            ORDER BY line_no, seq DESC) a WHERE a.action <> 'remove') \
                 FROM retail.restaurant_order_lines WHERE order_id = $1",
            )
            .bind(order),
        )
        .await?
        .ok_or(sqlx::Error::RowNotFound)?;
    Ok(NextRecord {
        seq,
        line_no,
        active,
    })
}

#[allow(clippy::too_many_arguments)]
async fn record_line(
    tx: &mut CommandTx<Retail>,
    order: Uuid,
    seq: i32,
    line_no: i16,
    action: &'static str,
    line: &LineNow,
    quantity: Option<i32>,
    actor: Actor,
) -> Result<(), sqlx::Error> {
    let organization = tx.organization_id().as_uuid();
    tx.execute(
        sqlx::query(
            "INSERT INTO retail.restaurant_order_lines \
               (organization_id, order_id, seq, line_no, action, product_ref, product_name, \
                unit_price_minor, quantity, recorded_by_user_id, device_ref, \
                cashier_session_ref, recorded_at) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, clock_timestamp())",
        )
        .bind(organization)
        .bind(order)
        .bind(seq)
        .bind(line_no)
        .bind(action)
        .bind(line.product_ref)
        .bind(&line.product_name)
        .bind(line.unit_price_minor)
        .bind(quantity)
        .bind(actor.user)
        .bind(actor.device)
        .bind(actor.session),
    )
    .await?;
    Ok(())
}

/// `open_order` (V5): permission `sale.create`, at the cashier's till, keyed
/// by the order id the device made (a v7 id, like a sale id). The order goes
/// in the till's open session at `table_id` or, left out, at no table
/// (takeaway). Refusals stored: `product_not_enabled`, `order_id_invalid`,
/// `session_closed`, `table_not_found`, `table_closed` and
/// `table_has_open_order` (a table has one open order at a time). The call
/// number is the server's, one more than the session's highest. Audited.
pub async fn open_order(
    pool: &PgPool,
    cashier: &Cashier,
    correlation_id: &str,
    order_id: Uuid,
    table_id: Option<Uuid>,
) -> Result<Completed, CommandError> {
    let key: IdempotencyKey = order_id
        .to_string()
        .parse()
        .map_err(|_| refused(OrderRefusal::OrderIdInvalid))?;
    let canonical = format!(
        "{order_id}|{}",
        table_id.map(|t| t.to_string()).unwrap_or_default()
    );
    let command = Command::new(
        "open_order",
        key,
        Fingerprint::new(1, canonical.as_bytes()),
        correlation_id,
    );
    let till = cashier.till_id();
    let actor = Actor::of(cashier);
    CommandTx::run_pos(
        pool,
        cashier,
        CREATE,
        command,
        |tx: &mut CommandTx<Retail>| {
            Box::pin(async move {
                if let Some(refusal) = require_product(tx, Product::Restaurant).await? {
                    return Ok(refusal);
                }
                let now_ms: i64 = tx
                    .fetch_scalar(sqlx::query_scalar(
                        "SELECT (extract(epoch FROM clock_timestamp()) * 1000)::bigint",
                    ))
                    .await?;
                if let Err(refusal) = check_order_id(order_id, now_ms) {
                    return refuse(refusal.code());
                }
                let session: Option<(Uuid, String, Uuid)> = tx
                    .fetch_optional(
                        sqlx::query_as(
                            "SELECT id, state, branch_ref FROM retail.till_sessions \
                             WHERE till_id = $1 AND state IN ('open', 'counting') FOR SHARE",
                        )
                        .bind(till),
                    )
                    .await?;
                let Some((session_id, state, branch)) = session else {
                    return refuse("session_closed");
                };
                if state != "open" {
                    return refuse("session_closed");
                }
                if let Some(table) = table_id {
                    // A table is a place in one branch (V5): another
                    // branch's table is as if not there.
                    let found: Option<(String,)> = tx
                        .fetch_optional(
                            sqlx::query_as(
                                "SELECT status FROM retail.restaurant_tables \
                                 WHERE id = $1 AND branch_ref = $2 FOR UPDATE",
                            )
                            .bind(table)
                            .bind(branch),
                        )
                        .await?;
                    match found.as_ref().map(|f| f.0.as_str()) {
                        None => return refuse("table_not_found"),
                        Some("closed") => return refuse("table_closed"),
                        Some(_) => {}
                    }
                    let busy: bool = tx
                        .fetch_scalar(
                            sqlx::query_scalar(
                                "SELECT EXISTS (SELECT 1 FROM retail.restaurant_orders \
                                 WHERE table_id = $1 AND status = 'open')",
                            )
                            .bind(table),
                        )
                        .await?;
                    if busy {
                        return refuse("table_has_open_order");
                    }
                }
                // One open at a time per session, so the call numbers don't collide.
                let organization = tx.organization_id().as_uuid();
                tx.execute(
                    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
                        .bind(format!("restaurant_order_call:{organization}:{session_id}")),
                )
                .await?;
                let call_number: i32 = tx
                    .fetch_scalar(
                        sqlx::query_scalar(
                            "SELECT (COALESCE(max(call_number), 0) + 1)::int \
                             FROM retail.restaurant_orders WHERE till_session_id = $1",
                        )
                        .bind(session_id),
                    )
                    .await?;
                tx.execute(
                    sqlx::query(
                        "INSERT INTO retail.restaurant_orders \
                           (id, organization_id, till_session_id, table_id, call_number, \
                            created_by_user_id, device_ref, cashier_session_ref, status, \
                            created_at, version) \
                         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, 'open', clock_timestamp(), 1)",
                    )
                    .bind(order_id)
                    .bind(organization)
                    .bind(session_id)
                    .bind(table_id)
                    .bind(call_number)
                    .bind(actor.user)
                    .bind(actor.device)
                    .bind(actor.session),
                )
                .await?;
                Ok(Decision::Commit {
                    result: shown(tx, order_id).await?,
                    audit: Audit::new("open_order", "restaurant_order", order_id),
                    events: vec![],
                })
            })
        },
    )
    .await
}

/// `add_order_line` (V5): permission `sale.create`, by any cashier at the
/// order's till. The line takes the product's name and price as they are now
/// and keeps them; a later price change never reaches it. `quantity` is 1 to
/// 9999 (`quantity_invalid`, before the transaction). Refusals stored:
/// `product_not_enabled`, `order_not_found`, `order_not_open`,
/// `too_many_lines` (200 at once), `product_not_found`, `product_inactive`,
/// `currency_mismatch`. Audited.
pub async fn add_order_line(
    pool: &PgPool,
    cashier: &Cashier,
    key: IdempotencyKey,
    correlation_id: &str,
    order_id: Uuid,
    product_id: Uuid,
    quantity: u32,
) -> Result<Completed, CommandError> {
    check_quantity(quantity).map_err(refused)?;
    let canonical = format!("{order_id}|{product_id}|{quantity}");
    let command = Command::new(
        "add_order_line",
        key,
        Fingerprint::new(1, canonical.as_bytes()),
        correlation_id,
    );
    let till = cashier.till_id();
    let actor = Actor::of(cashier);
    CommandTx::run_pos(
        pool,
        cashier,
        CREATE,
        command,
        |tx: &mut CommandTx<Retail>| {
            Box::pin(async move {
                if let Some(refusal) = require_product(tx, Product::Restaurant).await? {
                    return Ok(refusal);
                }
                let locked = match lock_open_order(tx, till, order_id).await? {
                    Ok(locked) => locked,
                    Err(code) => return refuse(code),
                };
                let next = next_record(tx, order_id).await?;
                if let Err(refusal) = check_room_for_a_line(next.active as usize) {
                    return refuse(refusal.code());
                }
                if next.line_no > LAST_LINE_NO {
                    return refuse(OrderRefusal::TooManyLines.code());
                }
                let product: Option<(String, i64, String, bool)> = tx
                    .fetch_optional(
                        sqlx::query_as(
                            "SELECT name, unit_price_minor, currency::text, active \
                             FROM retail.products WHERE id = $1",
                        )
                        .bind(product_id),
                    )
                    .await?;
                let Some((name, price, product_currency, active)) = product else {
                    return refuse("product_not_found");
                };
                if !active {
                    return refuse("product_inactive");
                }
                if product_currency != locked.session_currency {
                    return refuse("currency_mismatch");
                }
                let line = LineNow {
                    product_ref: product_id,
                    product_name: name,
                    unit_price_minor: price,
                };
                record_line(
                    tx,
                    order_id,
                    next.seq,
                    next.line_no,
                    "add",
                    &line,
                    Some(quantity as i32),
                    actor,
                )
                .await?;
                Ok(Decision::Commit {
                    result: shown(tx, order_id).await?,
                    audit: Audit::new("add_order_line", "restaurant_order", order_id),
                    events: vec![],
                })
            })
        },
    )
    .await
}

/// `set_order_line_quantity` (V5): permission `sale.create`, by any cashier at
/// the order's till. A new record for the line, at the price it was added at.
/// Refusals stored: `product_not_enabled`, `order_not_found`,
/// `order_not_open`, `line_not_found` (no such line, or already removed).
/// Audited.
pub async fn set_order_line_quantity(
    pool: &PgPool,
    cashier: &Cashier,
    key: IdempotencyKey,
    correlation_id: &str,
    order_id: Uuid,
    line_no: i16,
    quantity: u32,
) -> Result<Completed, CommandError> {
    check_quantity(quantity).map_err(refused)?;
    let canonical = format!("{order_id}|{line_no}|{quantity}");
    let command = Command::new(
        "set_order_line_quantity",
        key,
        Fingerprint::new(1, canonical.as_bytes()),
        correlation_id,
    );
    let till = cashier.till_id();
    let actor = Actor::of(cashier);
    CommandTx::run_pos(
        pool,
        cashier,
        CREATE,
        command,
        |tx: &mut CommandTx<Retail>| {
            Box::pin(async move {
                if let Some(refusal) = require_product(tx, Product::Restaurant).await? {
                    return Ok(refusal);
                }
                if let Err(code) = lock_open_order(tx, till, order_id).await? {
                    return refuse(code);
                }
                let Some(line) = line_now(tx, order_id, line_no).await? else {
                    return refuse("line_not_found");
                };
                let next = next_record(tx, order_id).await?;
                record_line(
                    tx,
                    order_id,
                    next.seq,
                    line_no,
                    "set_quantity",
                    &line,
                    Some(quantity as i32),
                    actor,
                )
                .await?;
                Ok(Decision::Commit {
                    result: shown(tx, order_id).await?,
                    audit: Audit::new("set_order_line_quantity", "restaurant_order", order_id),
                    events: vec![],
                })
            })
        },
    )
    .await
}

/// `remove_order_line` (V5): permission `sale.create`, by any cashier at the
/// order's till. A new record that removes the line; its number is never used
/// again. Refusals stored as for [`set_order_line_quantity`]. Audited.
pub async fn remove_order_line(
    pool: &PgPool,
    cashier: &Cashier,
    key: IdempotencyKey,
    correlation_id: &str,
    order_id: Uuid,
    line_no: i16,
) -> Result<Completed, CommandError> {
    let canonical = format!("{order_id}|{line_no}");
    let command = Command::new(
        "remove_order_line",
        key,
        Fingerprint::new(1, canonical.as_bytes()),
        correlation_id,
    );
    let till = cashier.till_id();
    let actor = Actor::of(cashier);
    CommandTx::run_pos(
        pool,
        cashier,
        CREATE,
        command,
        |tx: &mut CommandTx<Retail>| {
            Box::pin(async move {
                if let Some(refusal) = require_product(tx, Product::Restaurant).await? {
                    return Ok(refusal);
                }
                if let Err(code) = lock_open_order(tx, till, order_id).await? {
                    return refuse(code);
                }
                let Some(line) = line_now(tx, order_id, line_no).await? else {
                    return refuse("line_not_found");
                };
                let next = next_record(tx, order_id).await?;
                record_line(
                    tx, order_id, next.seq, line_no, "remove", &line, None, actor,
                )
                .await?;
                Ok(Decision::Commit {
                    result: shown(tx, order_id).await?,
                    audit: Audit::new("remove_order_line", "restaurant_order", order_id),
                    events: vec![],
                })
            })
        },
    )
    .await
}

/// `cancel_order` (V5): permission `sale.create`, at the order's till, by
/// the cashier who opened it or by anyone there holding `till.manage`
/// (Owner, Manager), with a reason (`reason_required`,
/// `reason_too_long`, `reason_invalid`, before the transaction). A cancelled
/// order stays on record and never becomes a bill. Refusals stored:
/// `product_not_enabled`, `order_not_found`, `order_not_open`,
/// `cancel_not_allowed` (another cashier without `till.manage`). Audited,
/// and the order records who cancelled it.
pub async fn cancel_order(
    pool: &PgPool,
    cashier: &Cashier,
    key: IdempotencyKey,
    correlation_id: &str,
    order_id: Uuid,
    reason: &str,
) -> Result<Completed, CommandError> {
    let reason = cancel_reason(reason).map_err(refused)?;
    let canonical = format!("{order_id}|{reason}");
    let command = Command::new(
        "cancel_order",
        key,
        Fingerprint::new(1, canonical.as_bytes()),
        correlation_id,
    );
    let till = cashier.till_id();
    let actor = Actor::of(cashier);
    let user = actor.user;
    CommandTx::run_pos(
        pool,
        cashier,
        CREATE,
        command,
        |tx: &mut CommandTx<Retail>| {
            let reason = reason.clone();
            Box::pin(async move {
                if let Some(refusal) = require_product(tx, Product::Restaurant).await? {
                    return Ok(refusal);
                }
                let locked = match lock_open_order(tx, till, order_id).await? {
                    Ok(locked) => locked,
                    Err(code) => return refuse(code),
                };
                // As for closing a till session: its opener, or anyone at
                // the till holding `till.manage` (finding 3, 26 Dec 2026).
                let opener = locked.opener == user;
                let manages: bool = opener
                    || tx
                        .fetch_scalar(
                            sqlx::query_scalar(
                                "SELECT EXISTS (SELECT 1 FROM organization.member_permissions_v1 \
                                 WHERE user_id = $1 AND permission_code = 'till.manage' \
                                   AND membership_status = 'active')",
                            )
                            .bind(user),
                        )
                        .await?;
                if let Err(refusal) = check_may_cancel(opener, manages) {
                    return refuse(refusal.code());
                }
                tx.execute(
                    sqlx::query(
                        "UPDATE retail.restaurant_orders \
                         SET status = 'cancelled', cancel_reason = $2, cancelled_by_user_id = $3, \
                             cancelled_at = clock_timestamp(), version = version + 1 \
                         WHERE id = $1",
                    )
                    .bind(order_id)
                    .bind(&reason)
                    .bind(user),
                )
                .await?;
                Ok(Decision::Commit {
                    result: shown(tx, order_id).await?,
                    audit: Audit::new("cancel_order", "restaurant_order", order_id),
                    events: vec![],
                })
            })
        },
    )
    .await
}

/// One order of the cashier's till, as it stands, or none (also for another
/// till's or another organization's). `product_not_enabled` outside
/// Restaurant.
pub async fn get_order(
    pool: &PgPool,
    cashier: &Cashier,
    order_id: Uuid,
) -> Result<Option<Value>, CommandError> {
    let mut tx = ReadTx::<Retail>::begin_pos(pool, cashier, None).await?;
    require_product_for_read(&mut tx, Product::Restaurant).await?;
    let text: Option<(String,)> = tx
        .fetch_optional(
            sqlx::query_as(concat!(order_json!(), " AND ts.till_id = $2"))
                .bind(order_id)
                .bind(cashier.till_id()),
        )
        .await?;
    tx.finish().await?;
    text.map(|(text,)| serde_json::from_str(&text))
        .transpose()
        .map_err(|e| CommandError::Database(sqlx::Error::Decode(Box::new(e))))
}
