//! The staff side of ordering by guests (04 §8.4; V32, M3, decided by Mwapsam
//! 31 Dec 2026). An Owner or Manager (`table.manage`) says what each branch's
//! guests can do and at which till, and makes the codes on its tables. Anyone
//! who sells there (`sale.create`), at any till of the branch, confirms or
//! refuses a phone's first order and ends a sitting no one confirmed.
//! Lock order: as in `restaurant_guest.rs`.

use scanpay_tx::{
    Audit, Cashier, Command, CommandError, CommandTx, Completed, Decision, Fingerprint, ReadTx,
    SignedIn, Terminal, domain::Retail,
};
use scanpay_types::{IdempotencyKey, Product, new_id};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use super::decider::{Decider, disconnected_till};
use super::organization_product::{require_product, require_product_for_read};
use super::restaurant_guest::{
    Sitting, accept, close, guest_order_json, guest_order_shown, guest_orders_from, lock_sitting,
    parse, refuse_waiting,
};
use super::restaurant_order::{Actor, insert_open_order, table_is_busy};
use crate::domain::restaurant_guest::{GuestSetting, new_table_code};
use crate::domain::restaurant_order::{cancel_reason, check_open};

const MANAGE: &str = "table.manage";
const SERVE: &str = "sale.create";

/// The most rows one read returns: a venue has a few dozen tables (Proposed).
const LIST_LIMIT: i64 = 500;

fn refuse(code: &'static str) -> Result<Decision, sqlx::Error> {
    Ok(Decision::Refuse { code })
}

/// A branch's setting as the API shows it. One never set is off, version 0.
macro_rules! setting_json {
    () => {
        "SELECT json_build_object( \
           'branch_id', b.id, \
           'mode', COALESCE(s.mode, 'off'), \
           'till_id', s.till_id, \
           'version', COALESCE(s.version, 0))::text \
         FROM shared.branch_v1 b \
         LEFT JOIN retail.restaurant_guest_settings s ON s.branch_ref = b.id "
    };
}

/// `set_guest_settings` (V32, M3): permission `table.manage`. What guests in a
/// branch can do with a table's code: nothing, read the menu, or order too,
/// at one active till of that branch. Needs the setting's `version`, 0 when it was
/// never set. Turning ordering off stops it at once everywhere in the branch;
/// another till takes only tables that start ordering from then. Refusals
/// stored: `product_not_enabled`, `branch_not_found`, `till_not_found` (also
/// another branch's), `till_inactive`, `version_conflict`. Audited.
pub async fn set_guest_settings(
    pool: &PgPool,
    signed_in: &SignedIn,
    key: IdempotencyKey,
    correlation_id: &str,
    branch_id: Uuid,
    version: i32,
    setting: GuestSetting,
) -> Result<Completed, CommandError> {
    let canonical = format!(
        "{branch_id}|{version}|{}|{}",
        setting.mode(),
        setting.till().map(|t| t.to_string()).unwrap_or_default()
    );
    let command = Command::new(
        "set_guest_settings",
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
                let branch: Option<(Uuid,)> = tx
                    .fetch_optional(
                        sqlx::query_as(
                            "SELECT id FROM shared.branch_v1 WHERE id = $1 AND status = 'active'",
                        )
                        .bind(branch_id),
                    )
                    .await?;
                if branch.is_none() {
                    return refuse("branch_not_found");
                }
                if let Some(till) = setting.till() {
                    let status: Option<(String,)> = tx
                        .fetch_optional(
                            sqlx::query_as(
                                "SELECT status FROM retail.tills \
                                 WHERE id = $1 AND branch_ref = $2 FOR SHARE",
                            )
                            .bind(till)
                            .bind(branch_id),
                        )
                        .await?;
                    match status.as_ref().map(|(status,)| status.as_str()) {
                        None => return refuse("till_not_found"),
                        Some("active") => {}
                        Some(_) => return refuse("till_inactive"),
                    }
                }
                let organization = tx.organization_id().as_uuid();
                // Two first settings at once: the second finds the row.
                let changed = if version == 0 {
                    tx.execute(
                        sqlx::query(
                            "INSERT INTO retail.restaurant_guest_settings \
                               (organization_id, branch_ref, mode, till_id, updated_by_user_id, \
                                updated_at, version) \
                             VALUES ($1, $2, $3, $4, $5, clock_timestamp(), 1) \
                             ON CONFLICT DO NOTHING",
                        )
                        .bind(organization)
                        .bind(branch_id)
                        .bind(setting.mode())
                        .bind(setting.till())
                        .bind(user),
                    )
                    .await?
                } else {
                    tx.execute(
                        sqlx::query(
                            "UPDATE retail.restaurant_guest_settings \
                             SET mode = $3, till_id = $4, updated_by_user_id = $5, \
                                 updated_at = clock_timestamp(), version = version + 1 \
                             WHERE branch_ref = $1 AND version = $2",
                        )
                        .bind(branch_id)
                        .bind(version)
                        .bind(setting.mode())
                        .bind(setting.till())
                        .bind(user),
                    )
                    .await?
                };
                if changed == 0 {
                    return refuse("version_conflict");
                }
                let text: String = tx
                    .fetch_scalar(
                        sqlx::query_scalar(concat!(setting_json!(), "WHERE b.id = $1"))
                            .bind(branch_id),
                    )
                    .await?;
                Ok(Decision::Commit {
                    result: parse(&text)?,
                    audit: Audit::new("set_guest_settings", "branch", branch_id)
                        .reason(setting.mode().to_owned()),
                    events: vec![],
                })
            })
        },
    )
    .await
}

fn rows(found: Vec<(String,)>) -> Result<Vec<Value>, CommandError> {
    found
        .iter()
        .map(|(text,)| parse(text).map_err(CommandError::Database))
        .collect()
}

/// Every active branch's setting, for anyone holding `table.manage`.
pub async fn list_guest_settings(
    pool: &PgPool,
    signed_in: &SignedIn,
) -> Result<Vec<Value>, CommandError> {
    let mut tx = ReadTx::<Retail>::begin_member(pool, signed_in, Some(MANAGE)).await?;
    require_product_for_read(&mut tx, Product::Restaurant).await?;
    let found = tx
        .fetch_all(
            sqlx::query_as(concat!(
                setting_json!(),
                "WHERE b.status = 'active' ORDER BY b.id LIMIT $1"
            ))
            .bind(LIST_LIMIT),
        )
        .await?;
    tx.finish().await?;
    rows(found)
}

/// A working code `c`, with its table's name.
macro_rules! code_json {
    () => {
        "SELECT json_build_object( \
           'code_id', c.id, \
           'code', c.code, \
           'branch_id', c.branch_ref, \
           'table_id', c.table_id, \
           'table_name', t.name, \
           'created_at', to_char(c.created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"') \
         )::text \
         FROM retail.restaurant_table_codes c \
         LEFT JOIN retail.restaurant_tables t \
           ON t.organization_id = c.organization_id AND t.id = c.table_id "
    };
}

/// What a code opens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodeFor {
    Table(Uuid),
    /// The menu alone, for a whole branch.
    Menu {
        branch: Uuid,
    },
}

/// `replace_table_code` (V32, M3): permission `table.manage`. Makes the code of
/// a table, or of a branch's menu. The one before it, if any, stops at once:
/// guests who already joined a sitting with it stay. Refusals stored:
/// `product_not_enabled`, `table_not_found`, `table_closed`,
/// `branch_not_found`. Audited, without the code.
pub async fn replace_table_code(
    pool: &PgPool,
    signed_in: &SignedIn,
    key: IdempotencyKey,
    correlation_id: &str,
    code_for: CodeFor,
) -> Result<Completed, CommandError> {
    let canonical = match code_for {
        CodeFor::Table(table) => format!("table|{table}"),
        CodeFor::Menu { branch } => format!("menu|{branch}"),
    };
    let command = Command::new(
        "replace_table_code",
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
                let organization = tx.organization_id().as_uuid();
                let (branch, table) = match code_for {
                    CodeFor::Table(table) => {
                        let found: Option<(Uuid, String)> = tx
                            .fetch_optional(
                                sqlx::query_as(
                                    "SELECT branch_ref, status FROM retail.restaurant_tables \
                                     WHERE id = $1 FOR UPDATE",
                                )
                                .bind(table),
                            )
                            .await?;
                        match found {
                            None => return refuse("table_not_found"),
                            Some((_, status)) if status == "closed" => {
                                return refuse("table_closed");
                            }
                            Some((branch, _)) => (branch, Some(table)),
                        }
                    }
                    CodeFor::Menu { branch } => {
                        let found: Option<(Uuid,)> = tx
                            .fetch_optional(
                                sqlx::query_as(
                                    "SELECT id FROM shared.branch_v1 \
                                     WHERE id = $1 AND status = 'active'",
                                )
                                .bind(branch),
                            )
                            .await?;
                        if found.is_none() {
                            return refuse("branch_not_found");
                        }
                        // One replacement at a time; a table has its own lock.
                        tx.execute(
                            sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
                                .bind(format!("restaurant_menu_code:{organization}:{branch}")),
                        )
                        .await?;
                        (branch, None)
                    }
                };
                tx.execute(
                    sqlx::query(
                        "UPDATE retail.restaurant_table_codes \
                         SET status = 'revoked', revoked_at = clock_timestamp(), \
                             revoked_by_user_id = $3 \
                         WHERE branch_ref = $1 AND table_id IS NOT DISTINCT FROM $2 \
                           AND status = 'active'",
                    )
                    .bind(branch)
                    .bind(table)
                    .bind(user),
                )
                .await?;
                let id = new_id();
                tx.execute(
                    sqlx::query(
                        "INSERT INTO retail.restaurant_table_codes \
                           (organization_id, id, branch_ref, table_id, code, status, \
                            created_by_user_id, created_at) \
                         VALUES ($1, $2, $3, $4, $5, 'active', $6, clock_timestamp())",
                    )
                    .bind(organization)
                    .bind(id)
                    .bind(branch)
                    .bind(table)
                    .bind(new_table_code())
                    .bind(user),
                )
                .await?;
                let text: String = tx
                    .fetch_scalar(
                        sqlx::query_scalar(concat!(code_json!(), "WHERE c.id = $1")).bind(id),
                    )
                    .await?;
                Ok(Decision::Commit {
                    result: parse(&text)?,
                    audit: Audit::new("replace_table_code", "restaurant_table_code", id),
                    events: vec![],
                })
            })
        },
    )
    .await
}

/// The working codes of one branch, to print: its menu's, then its tables' by
/// name. Permission `table.manage`.
pub async fn list_table_codes(
    pool: &PgPool,
    signed_in: &SignedIn,
    branch_id: Uuid,
) -> Result<Vec<Value>, CommandError> {
    let mut tx = ReadTx::<Retail>::begin_member(pool, signed_in, Some(MANAGE)).await?;
    require_product_for_read(&mut tx, Product::Restaurant).await?;
    let found = tx
        .fetch_all(
            sqlx::query_as(concat!(
                code_json!(),
                "WHERE c.branch_ref = $1 AND c.status = 'active' \
                   AND (t.id IS NULL OR t.status = 'active') \
                 ORDER BY t.name IS NOT NULL, lower(t.name), c.id LIMIT $2"
            ))
            .bind(branch_id)
            .bind(LIST_LIMIT),
        )
        .await?;
    tx.finish().await?;
    rows(found)
}

/// The guest orders waiting for staff in this till's branch, oldest first, at
/// most 100: any till there can answer them. With more, each table's oldest
/// come before any table's next, so a full table never hides another.
pub async fn list_waiting_guest_orders(
    pool: &PgPool,
    cashier: &Cashier,
) -> Result<Vec<Value>, CommandError> {
    let mut tx = ReadTx::<Retail>::begin_pos(pool, cashier, Some(SERVE)).await?;
    require_product_for_read(&mut tx, Product::Restaurant).await?;
    let found = tx
        .fetch_all(
            sqlx::query_as(concat!(
                "SELECT ",
                guest_order_json!(),
                "::text",
                guest_orders_from!(),
                "WHERE g.id IN ( \
                   SELECT w.id FROM ( \
                     SELECT o.id, o.sent_at, row_number() OVER ( \
                              PARTITION BY o.sitting_id ORDER BY o.sent_at, o.id) AS place \
                       FROM retail.restaurant_guest_orders o \
                       JOIN retail.restaurant_sittings s \
                         ON s.organization_id = o.organization_id AND s.id = o.sitting_id \
                       JOIN retail.till_sessions t \
                         ON t.organization_id = s.organization_id AND t.id = s.till_session_id \
                      WHERE o.state = 'waiting' AND s.state <> 'closed' AND t.branch_ref = \
                            (SELECT branch_ref FROM retail.tills WHERE id = $1)) w \
                   ORDER BY w.place, w.sent_at, w.id LIMIT 100) \
                 ORDER BY g.sent_at, g.id"
            ))
            .bind(cashier.till_id()),
        )
        .await?;
    tx.finish().await?;
    rows(found)
}

/// A guest order, locked with its sitting.
struct Waiting {
    sitting: Sitting,
    phone: Uuid,
    state: String,
}

/// What staff find when they answer a guest order: it, still in a live
/// sitting; or `Err` with how it ended, for the one who comes second. At a
/// till, only its branch's; `None` for a manager, who answers any branch's.
async fn lock_guest_order(
    tx: &mut CommandTx<Retail>,
    till: Option<Uuid>,
    guest_order: Uuid,
) -> Result<Option<Result<Waiting, String>>, sqlx::Error> {
    let found: Option<(Uuid, Uuid)> = tx
        .fetch_optional(
            sqlx::query_as(concat!(
                "SELECT g.sitting_id, g.guest_phone_id",
                guest_orders_from!(),
                "WHERE g.id = $1 \
                   AND ($2::uuid IS NULL \
                        OR ts.branch_ref = (SELECT branch_ref FROM retail.tills WHERE id = $2))"
            ))
            .bind(guest_order)
            .bind(till),
        )
        .await?;
    let Some((sitting, phone)) = found else {
        return Ok(None);
    };
    let sitting = lock_sitting(tx, sitting).await?;
    let (state,): (String,) = tx
        .fetch_optional(
            sqlx::query_as(
                "SELECT state FROM retail.restaurant_guest_orders WHERE id = $1 FOR UPDATE",
            )
            .bind(guest_order),
        )
        .await?
        .ok_or(sqlx::Error::RowNotFound)?;
    Ok(Some(match sitting {
        Some(sitting) => Ok(Waiting {
            sitting,
            phone,
            state,
        }),
        None => Err(state),
    }))
}

/// `confirm_guest_order` (V32, M3): permission `sale.create`, at any till of
/// the table's branch. In one transaction: the phone is confirmed, so its
/// later orders need no one; for the table's first, its order opens on the
/// guest-order till and the sitting with it; and the dishes go onto it and to
/// the kitchen. Confirming one already accepted returns it as it is. Refusals
/// stored: `product_not_enabled`, `guest_order_not_found` (also another
/// branch's), `guest_order_decided` (refused, or its sitting ended),
/// `session_closed`, `table_has_open_order` (staff opened one there since),
/// `order_not_open` (it has a bill), `guest_order_changed`, `too_many_lines`, and a dish's
/// own, as for a line added at the till. Audited.
pub async fn confirm_guest_order(
    pool: &PgPool,
    cashier: &Cashier,
    key: IdempotencyKey,
    correlation_id: &str,
    guest_order_id: Uuid,
) -> Result<Completed, CommandError> {
    let command = Command::new(
        "confirm_guest_order",
        key,
        Fingerprint::new(1, guest_order_id.to_string().as_bytes()),
        correlation_id,
    );
    let (till, actor) = (cashier.till_id(), Actor::of(cashier));
    CommandTx::run_pos(
        pool,
        cashier,
        SERVE,
        command,
        |tx: &mut CommandTx<Retail>| {
            Box::pin(async move {
                if let Some(refusal) = require_product(tx, Product::Restaurant).await? {
                    return Ok(refusal);
                }
                let waiting = match lock_guest_order(tx, Some(till), guest_order_id).await? {
                    None => return refuse("guest_order_not_found"),
                    Some(Ok(waiting)) if waiting.state == "waiting" => Some(waiting),
                    Some(Ok(Waiting { state, .. }) | Err(state)) if state == "accepted" => None,
                    Some(_) => return refuse("guest_order_decided"),
                };
                if let Some(Waiting { sitting, phone, .. }) = waiting {
                    if !sitting.session_open {
                        return refuse("session_closed");
                    }
                    let order = match sitting.order {
                        Some((order, status)) => {
                            if let Err(refusal) = check_open(status) {
                                return refuse(refusal.code());
                            }
                            order
                        }
                        None => {
                            if table_is_busy(tx, sitting.table).await? {
                                return refuse("table_has_open_order");
                            }
                            open_table(tx, &sitting, actor).await?
                        }
                    };
                    tx.execute(
                        sqlx::query(
                            "UPDATE retail.restaurant_guest_phones \
                             SET confirmed_by_user_id = $2, confirmed_at = clock_timestamp() \
                             WHERE id = $1 AND confirmed_at IS NULL",
                        )
                        .bind(phone)
                        .bind(actor.user),
                    )
                    .await?;
                    if let Err(code) =
                        accept(tx, &sitting, order, guest_order_id, Some(actor.user)).await?
                    {
                        return refuse(code);
                    }
                }
                Ok(Decision::Commit {
                    result: guest_order_shown(tx, guest_order_id).await?,
                    audit: Audit::new(
                        "confirm_guest_order",
                        "restaurant_guest_order",
                        guest_order_id,
                    ),
                    events: vec![],
                })
            })
        },
    )
    .await
}

/// Opens the table's order on the sitting's till, and the sitting with it.
async fn open_table(
    tx: &mut CommandTx<Retail>,
    sitting: &Sitting,
    actor: Actor,
) -> Result<Uuid, sqlx::Error> {
    let order = new_id();
    insert_open_order(tx, order, sitting.session, Some(sitting.table), actor).await?;
    tx.execute(
        sqlx::query(
            "UPDATE retail.restaurant_sittings \
             SET state = 'open', order_id = $2, confirmed_by_user_id = $3, \
                 confirmed_at = clock_timestamp(), version = version + 1 \
             WHERE id = $1",
        )
        .bind(sitting.id)
        .bind(order)
        .bind(actor.user),
    )
    .await?;
    Ok(order)
}

/// `refuse_guest_order` (V32, M3): permission `sale.create`, at any till of
/// the table's branch, with a reason the guest sees. `block_phone` also stops
/// that phone from ordering again in this sitting. A sitting no one confirmed
/// ends with its last waiting order. Refused before the transaction:
/// `reason_required`, `reason_too_long`, `reason_invalid`. Stored:
/// `product_not_enabled`, `guest_order_not_found`, `guest_order_decided`.
/// Audited.
pub async fn refuse_guest_order(
    pool: &PgPool,
    cashier: &Cashier,
    key: IdempotencyKey,
    correlation_id: &str,
    guest_order_id: Uuid,
    reason: &str,
    block_phone: bool,
) -> Result<Completed, CommandError> {
    let reason = cancel_reason(reason).map_err(|refusal| CommandError::Refused(refusal.code()))?;
    let canonical = format!("{guest_order_id}|{block_phone}|{reason}");
    let command = Command::new(
        "refuse_guest_order",
        key,
        Fingerprint::new(1, canonical.as_bytes()),
        correlation_id,
    );
    let (till, user) = (cashier.till_id(), cashier.user_id());
    CommandTx::run_pos(
        pool,
        cashier,
        SERVE,
        command,
        |tx: &mut CommandTx<Retail>| {
            let reason = reason.clone();
            Box::pin(async move {
                refuse_order(tx, Some(till), user, guest_order_id, &reason, block_phone).await
            })
        },
    )
    .await
}

/// `refuse_guest_order_as_member` (slice 2c): permission `till.manage`
/// (Owner, Manager), with the member's own token: any branch's waiting order,
/// so a lost till's session can close, as
/// [`super::cancel_order_as_member`] does for an order. It moves no money, so
/// it takes no step-up. Refusals as for [`refuse_guest_order`].
pub async fn refuse_guest_order_as_member(
    pool: &PgPool,
    signed_in: &SignedIn,
    key: IdempotencyKey,
    correlation_id: &str,
    guest_order_id: Uuid,
    reason: &str,
    block_phone: bool,
) -> Result<Completed, CommandError> {
    let reason = cancel_reason(reason).map_err(|refusal| CommandError::Refused(refusal.code()))?;
    let canonical = format!("{guest_order_id}|{block_phone}|{reason}");
    let command = Command::new(
        "refuse_guest_order_as_member",
        key,
        Fingerprint::new(1, canonical.as_bytes()),
        correlation_id,
    );
    let user = signed_in.user_id();
    CommandTx::run_member(
        pool,
        signed_in,
        "till.manage",
        command,
        |tx: &mut CommandTx<Retail>| {
            let reason = reason.clone();
            Box::pin(async move {
                refuse_order(tx, None, user, guest_order_id, &reason, block_phone).await
            })
        },
    )
    .await
}

/// `refuse_disconnected_guest_order` (slice 2c): permission `till.manage`, at
/// another till, in any branch, with the Owner's or Manager's PIN: one waiting
/// at a disconnected till. Refusals as for [`refuse_guest_order`], with
/// `till_still_connected` while that till has an active device.
pub async fn refuse_disconnected_guest_order(
    pool: &PgPool,
    at_till: &Terminal,
    key: IdempotencyKey,
    correlation_id: &str,
    guest_order_id: Uuid,
    reason: &str,
    block_phone: bool,
) -> Result<Completed, CommandError> {
    let reason = cancel_reason(reason).map_err(|refusal| CommandError::Refused(refusal.code()))?;
    let decider = Decider::AtTill(at_till);
    let canonical = format!(
        "{guest_order_id}|{block_phone}|{reason}{}",
        decider.fingerprint()
    );
    let command = Command::new(
        "refuse_disconnected_guest_order",
        key,
        Fingerprint::new(1, canonical.as_bytes()),
        correlation_id,
    );
    let user = at_till.user_id();
    decider
        .run(
            pool,
            "till.manage",
            command,
            move |tx: &mut CommandTx<Retail>| {
                let reason = reason.clone();
                Box::pin(async move {
                    let till = disconnected_till(
                        tx,
                        concat!("SELECT ts.till_id", guest_orders_from!(), "WHERE g.id = $1"),
                        guest_order_id,
                        "guest_order_not_found",
                    )
                    .await?;
                    match till {
                        Ok(_) => {
                            refuse_order(tx, None, user, guest_order_id, &reason, block_phone).await
                        }
                        Err(code) => refuse(code),
                    }
                })
            },
        )
        .await
}

/// Refuses a waiting guest order; `till` as for [`lock_guest_order`].
async fn refuse_order(
    tx: &mut CommandTx<Retail>,
    till: Option<Uuid>,
    user: Uuid,
    guest_order_id: Uuid,
    reason: &str,
    block_phone: bool,
) -> Result<Decision, sqlx::Error> {
    if let Some(refusal) = require_product(tx, Product::Restaurant).await? {
        return Ok(refusal);
    }
    let waiting = match lock_guest_order(tx, till, guest_order_id).await? {
        None => return refuse("guest_order_not_found"),
        Some(Ok(waiting)) if waiting.state == "waiting" => waiting,
        Some(_) => return refuse("guest_order_decided"),
    };
    tx.execute(
        sqlx::query(
            "UPDATE retail.restaurant_guest_orders \
             SET state = 'refused', refuse_reason = $3, decided_by_user_id = $2, \
                 decided_at = clock_timestamp(), version = version + 1 \
             WHERE id = $1",
        )
        .bind(guest_order_id)
        .bind(user)
        .bind(reason),
    )
    .await?;
    if block_phone {
        tx.execute(
            sqlx::query(
                "UPDATE retail.restaurant_guest_phones \
                 SET blocked_by_user_id = $2, blocked_at = clock_timestamp() \
                 WHERE id = $1 AND blocked_at IS NULL",
            )
            .bind(waiting.phone)
            .bind(user),
        )
        .await?;
    }
    let others_wait: bool = tx
        .fetch_scalar(
            sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM retail.restaurant_guest_orders \
                 WHERE sitting_id = $1 AND state = 'waiting')",
            )
            .bind(waiting.sitting.id),
        )
        .await?;
    if waiting.sitting.order.is_none() && !others_wait {
        close(tx, waiting.sitting.id, user, reason).await?;
    }
    Ok(Decision::Commit {
        result: guest_order_shown(tx, guest_order_id).await?,
        audit: Audit::new(
            "refuse_guest_order",
            "restaurant_guest_order",
            guest_order_id,
        ),
        events: vec![],
    })
}

/// Locks a live sitting of this till's branch: `sitting_not_found` (also
/// another branch's) or `sitting_closed` otherwise.
async fn lock_sitting_here(
    tx: &mut CommandTx<Retail>,
    till: Uuid,
    sitting: Uuid,
) -> Result<Result<Sitting, &'static str>, sqlx::Error> {
    let here: bool = tx
        .fetch_scalar(
            sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM retail.restaurant_sittings gs \
                   JOIN retail.till_sessions ts \
                     ON ts.organization_id = gs.organization_id AND ts.id = gs.till_session_id \
                 WHERE gs.id = $1 AND ts.branch_ref = \
                       (SELECT branch_ref FROM retail.tills WHERE id = $2))",
            )
            .bind(sitting)
            .bind(till),
        )
        .await?;
    if !here {
        return Ok(Err("sitting_not_found"));
    }
    Ok(lock_sitting(tx, sitting).await?.ok_or("sitting_closed"))
}

/// `refuse_waiting_orders` (V32, M3; review of PR 35): permission
/// `sale.create`, at any till of the table's branch: refuses every order
/// waiting at a table, for one reason the guests see, whether or not the
/// table has an order of its own. `block_phones` also stops the phones that
/// sent them from ordering again in this sitting. As with the last refused
/// one by one, a sitting no one confirmed then ends. Refused before the
/// transaction as for [`refuse_guest_order`]. Stored: `product_not_enabled`,
/// `sitting_not_found` (also another branch's), `sitting_closed`. Audited.
pub async fn refuse_waiting_orders(
    pool: &PgPool,
    cashier: &Cashier,
    key: IdempotencyKey,
    correlation_id: &str,
    sitting_id: Uuid,
    reason: &str,
    block_phones: bool,
) -> Result<Completed, CommandError> {
    let reason = cancel_reason(reason).map_err(|refusal| CommandError::Refused(refusal.code()))?;
    let canonical = format!("{sitting_id}|{block_phones}|{reason}");
    let command = Command::new(
        "refuse_waiting_orders",
        key,
        Fingerprint::new(1, canonical.as_bytes()),
        correlation_id,
    );
    let (till, user) = (cashier.till_id(), cashier.user_id());
    CommandTx::run_pos(
        pool,
        cashier,
        SERVE,
        command,
        |tx: &mut CommandTx<Retail>| {
            let reason = reason.clone();
            Box::pin(async move {
                if let Some(refusal) = require_product(tx, Product::Restaurant).await? {
                    return Ok(refusal);
                }
                let sitting = match lock_sitting_here(tx, till, sitting_id).await? {
                    Ok(sitting) => sitting,
                    Err(code) => return refuse(code),
                };
                if block_phones {
                    tx.execute(
                        sqlx::query(
                            "UPDATE retail.restaurant_guest_phones p \
                             SET blocked_by_user_id = $2, blocked_at = clock_timestamp() \
                             WHERE p.sitting_id = $1 AND p.blocked_at IS NULL \
                               AND EXISTS (SELECT 1 FROM retail.restaurant_guest_orders g \
                                           WHERE g.organization_id = p.organization_id \
                                             AND g.guest_phone_id = p.id AND g.state = 'waiting')",
                        )
                        .bind(sitting_id)
                        .bind(user),
                    )
                    .await?;
                }
                let refused = refuse_waiting(tx, sitting_id, user, &reason).await?;
                let ends = sitting.order.is_none();
                if ends {
                    close(tx, sitting_id, user, &reason).await?;
                }
                Ok(Decision::Commit {
                    result: json!({
                        "sitting_id": sitting_id,
                        "table_id": sitting.table,
                        "state": if ends { "closed" } else { "open" },
                        "refused_count": refused,
                    }),
                    audit: Audit::new("refuse_waiting_orders", "restaurant_sitting", sitting_id),
                    events: vec![],
                })
            })
        },
    )
    .await
}

/// `close_sitting` (V32, M3): permission `sale.create`, at any till of the
/// table's branch, with a reason: ends a sitting no one confirmed, refusing
/// every order waiting in it. One with an order ends when that is paid or
/// cancelled (`sitting_has_order`). Refused before the transaction as for
/// [`refuse_guest_order`]. Stored: `product_not_enabled`, `sitting_not_found`
/// (also another branch's), `sitting_closed`, `sitting_has_order`. Audited.
pub async fn close_sitting(
    pool: &PgPool,
    cashier: &Cashier,
    key: IdempotencyKey,
    correlation_id: &str,
    sitting_id: Uuid,
    reason: &str,
) -> Result<Completed, CommandError> {
    let reason = cancel_reason(reason).map_err(|refusal| CommandError::Refused(refusal.code()))?;
    let canonical = format!("{sitting_id}|{reason}");
    let command = Command::new(
        "close_sitting",
        key,
        Fingerprint::new(1, canonical.as_bytes()),
        correlation_id,
    );
    let (till, user) = (cashier.till_id(), cashier.user_id());
    CommandTx::run_pos(
        pool,
        cashier,
        SERVE,
        command,
        |tx: &mut CommandTx<Retail>| {
            let reason = reason.clone();
            Box::pin(async move {
                if let Some(refusal) = require_product(tx, Product::Restaurant).await? {
                    return Ok(refusal);
                }
                let sitting = match lock_sitting_here(tx, till, sitting_id).await? {
                    Ok(sitting) => sitting,
                    Err(code) => return refuse(code),
                };
                if sitting.order.is_some() {
                    return refuse("sitting_has_order");
                }
                close(tx, sitting_id, user, &reason).await?;
                Ok(Decision::Commit {
                    result: json!({
                        "sitting_id": sitting_id,
                        "table_id": sitting.table,
                        "state": "closed",
                        "close_reason": reason,
                    }),
                    audit: Audit::new("close_sitting", "restaurant_sitting", sitting_id),
                    events: vec![],
                })
            })
        },
    )
    .await
}
