//! Ordering by a restaurant's guests, from their phones (04 §8.4; V32, M3,
//! decided by Mwapsam 31 Dec 2026). A guest is no user: the code on their
//! table, or the token their phone joined with, says which organization and
//! table they are at, and they reach nothing else. The first order from a phone
//! waits for staff (`restaurant_guest_staff.rs`); later ones go straight to
//! the table's order and the kitchen. Nothing here starts or records a payment:
//! a guest only holds a share, for staff to record what was paid (V25).
//!
//! Lock order (TX-6): the till session, the table, its order, the sitting, the
//! guest order, then the menu and the kitchen's feed. Starting, joining and
//! confirming a sitting all lock the table, so none passes another; paying or
//! cancelling its order closes it, holding the order.

use scanpay_tx::{
    Audit, Command, CommandError, CommandTx, Completed, Decision, Fingerprint, Guest, GuestCaller,
    GuestCode, GuestToken, ReadTx, domain::Retail,
};
use scanpay_types::{IdempotencyKey, Product, new_id};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use super::organization_product::{require_product, require_product_for_read};
use super::restaurant_bill_share::{ShareMaker, make_share};
use super::restaurant_kitchen;
use super::restaurant_order::{Recorder, next_record, price_line, record_line, table_is_busy};
use crate::domain::restaurant_bill_share::ShareRequest;
use crate::domain::restaurant_guest::{
    GuestLine, GuestRefusal, MAX_WAITING, canonical, check_lines,
};
use crate::domain::restaurant_order::{OrderStatus, check_open, check_order_id};

/// A guest order `g`, in sitting `gs` at table `gt`, as staff and its own
/// guest see it.
macro_rules! guest_order_json {
    () => {
        "json_build_object( \
           'guest_order_id', g.id, \
           'sitting_id', g.sitting_id, \
           'table_id', gs.table_id, \
           'table_name', gt.name, \
           'state', g.state, \
           'refuse_reason', g.refuse_reason, \
           'sent_at', to_char(g.sent_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'), \
           'currency', 'ZMW', \
           'total_minor', (SELECT sum(l.unit_price_minor * l.quantity)::bigint \
                             FROM retail.restaurant_guest_order_lines l \
                            WHERE l.organization_id = g.organization_id \
                              AND l.guest_order_id = g.id), \
           'lines', (SELECT json_agg(json_build_object( \
               'line_no', l.line_no, \
               'product_id', l.product_ref, \
               'product_name', l.product_name, \
               'unit_price_minor', l.unit_price_minor, \
               'quantity', l.quantity, \
               'modifiers', COALESCE((SELECT json_agg(json_build_object( \
                    'modifier_id', m.id, 'name', m.name) ORDER BY x.place) \
                  FROM unnest(l.modifier_refs) WITH ORDINALITY x (id, place) \
                  JOIN retail.restaurant_modifiers m \
                    ON m.organization_id = l.organization_id AND m.id = x.id), '[]'::json), \
               'choices', COALESCE((SELECT json_agg(json_build_object( \
                    'choice_id', c.id, 'name', c.name, \
                    'option_id', o.id, 'option_name', o.name) ORDER BY x.place) \
                  FROM unnest(l.option_refs) WITH ORDINALITY x (id, place) \
                  JOIN retail.restaurant_choice_options o \
                    ON o.organization_id = l.organization_id AND o.id = x.id \
                  JOIN retail.restaurant_choices c \
                    ON c.organization_id = o.organization_id AND c.id = o.choice_id), \
                  '[]'::json), \
               'note', l.note) ORDER BY l.line_no) \
             FROM retail.restaurant_guest_order_lines l \
             WHERE l.organization_id = g.organization_id AND l.guest_order_id = g.id))"
    };
}
pub(super) use guest_order_json;

/// Guest orders `g` with their sitting `gs`, its table `gt` and its till
/// session `ts`.
macro_rules! guest_orders_from {
    () => {
        " FROM retail.restaurant_guest_orders g \
          JOIN retail.restaurant_sittings gs \
            ON gs.organization_id = g.organization_id AND gs.id = g.sitting_id \
          JOIN retail.restaurant_tables gt \
            ON gt.organization_id = gs.organization_id AND gt.id = gs.table_id \
          JOIN retail.till_sessions ts \
            ON ts.organization_id = gs.organization_id AND ts.id = gs.till_session_id "
    };
}
pub(super) use guest_orders_from;

pub(super) fn parse(text: &str) -> Result<Value, sqlx::Error> {
    serde_json::from_str(text).map_err(|e| sqlx::Error::Decode(Box::new(e)))
}

pub(super) async fn guest_order_shown(
    tx: &mut CommandTx<Retail>,
    guest_order: Uuid,
) -> Result<Value, sqlx::Error> {
    let text: String = tx
        .fetch_scalar(
            sqlx::query_scalar(concat!(
                "SELECT ",
                guest_order_json!(),
                "::text",
                guest_orders_from!(),
                "WHERE g.id = $1"
            ))
            .bind(guest_order),
        )
        .await?;
    parse(&text)
}

/// A live sitting, locked with its till session, table and order.
pub(super) struct Sitting {
    pub(super) id: Uuid,
    pub(super) table: Uuid,
    pub(super) session: Uuid,
    /// The till session is open, and not being counted.
    pub(super) session_open: bool,
    pub(super) currency: String,
    pub(super) branch: Uuid,
    /// Its order, once staff confirmed it.
    pub(super) order: Option<(Uuid, OrderStatus)>,
}

/// Locks a sitting in this module's order; `None` once it has closed.
pub(super) async fn lock_sitting(
    tx: &mut CommandTx<Retail>,
    sitting: Uuid,
) -> Result<Option<Sitting>, sqlx::Error> {
    let found: Option<(Uuid, Uuid)> = tx
        .fetch_optional(
            sqlx::query_as(
                "SELECT till_session_id, table_id FROM retail.restaurant_sittings WHERE id = $1",
            )
            .bind(sitting),
        )
        .await?;
    let Some((session, table)) = found else {
        return Ok(None);
    };
    let (session_state, currency, branch): (String, String, Uuid) = tx
        .fetch_optional(
            sqlx::query_as(
                "SELECT state, currency::text, branch_ref FROM retail.till_sessions \
                 WHERE id = $1 FOR SHARE",
            )
            .bind(session),
        )
        .await?
        .ok_or_else(|| sqlx::Error::Protocol("a sitting's session is missing".into()))?;
    lock_table(tx, table).await?;
    // Only under the table's lock does a sitting get its order.
    let order: Option<(Uuid, String)> = tx
        .fetch_optional(
            sqlx::query_as(
                "SELECT o.id, o.status FROM retail.restaurant_orders o \
                 WHERE o.id = (SELECT order_id FROM retail.restaurant_sittings WHERE id = $1) \
                 FOR UPDATE",
            )
            .bind(sitting),
        )
        .await?;
    let order = order
        .map(|(id, status)| OrderStatus::parse(&status).map(|status| (id, status)))
        .transpose()
        .map_err(|_| sqlx::Error::Protocol("an order has an unknown status".into()))?;
    let (state,): (String,) = tx
        .fetch_optional(
            sqlx::query_as("SELECT state FROM retail.restaurant_sittings WHERE id = $1 FOR UPDATE")
                .bind(sitting),
        )
        .await?
        .ok_or(sqlx::Error::RowNotFound)?;
    Ok((state != "closed").then_some(Sitting {
        id: sitting,
        table,
        session,
        session_open: session_state == "open",
        currency,
        branch,
        order,
    }))
}

/// Locks the table and says whether it is active.
async fn lock_table(tx: &mut CommandTx<Retail>, table: Uuid) -> Result<bool, sqlx::Error> {
    let status: Option<(String,)> = tx
        .fetch_optional(
            sqlx::query_as("SELECT status FROM retail.restaurant_tables WHERE id = $1 FOR UPDATE")
                .bind(table),
        )
        .await?;
    Ok(status.is_some_and(|(status,)| status == "active"))
}

/// Whether guests in `branch` may order now: its setting says so. `None` is
/// no; otherwise the till that takes new tables' orders.
async fn ordering_till(
    tx: &mut CommandTx<Retail>,
    branch: Uuid,
) -> Result<Option<Uuid>, sqlx::Error> {
    let till: Option<(Uuid,)> = tx
        .fetch_optional(
            sqlx::query_as(
                "SELECT till_id FROM retail.restaurant_guest_settings \
                 WHERE branch_ref = $1 AND mode = 'order'",
            )
            .bind(branch),
        )
        .await?;
    Ok(till.map(|(till,)| till))
}

/// The sitting a phone's first order joins or starts, and the phone's new id.
/// The code must still work (`code_not_found`) and be a table's
/// (`table_code_required`); ordering must be on, with its till open
/// (`ordering_closed`); and staff must not already be serving the table
/// (`table_served_by_staff`).
async fn sit_down(
    tx: &mut CommandTx<Retail>,
    code: &GuestCode,
    token_hash: [u8; 32],
) -> Result<Result<(Sitting, Uuid), &'static str>, sqlx::Error> {
    let works: Option<(i32,)> = tx
        .fetch_optional(
            sqlx::query_as(
                "SELECT 1 FROM retail.restaurant_table_codes \
                 WHERE id = $1 AND status = 'active' FOR SHARE",
            )
            .bind(code.id()),
        )
        .await?;
    if works.is_none() {
        return Ok(Err("code_not_found"));
    }
    let Some(table) = code.table_id() else {
        return Ok(Err("table_code_required"));
    };
    let Some(till) = ordering_till(tx, code.branch_id()).await? else {
        return Ok(Err("ordering_closed"));
    };
    // The till's session is locked before the table, as everywhere. A table
    // already sitting may be on the till chosen before this one.
    let session: Option<(Uuid,)> = tx
        .fetch_optional(
            sqlx::query_as(
                "SELECT id FROM retail.till_sessions WHERE till_id = $1 AND state = 'open' \
                 FOR SHARE",
            )
            .bind(till),
        )
        .await?;
    if !lock_table(tx, table).await? {
        return Ok(Err("code_not_found"));
    }
    let live: Option<(Uuid,)> = tx
        .fetch_optional(
            sqlx::query_as(
                "SELECT id FROM retail.restaurant_sittings \
                 WHERE table_id = $1 AND state <> 'closed'",
            )
            .bind(table),
        )
        .await?;
    let organization = tx.organization_id().as_uuid();
    let sitting = match live {
        Some((sitting,)) => sitting,
        None => {
            if table_is_busy(tx, table).await? {
                return Ok(Err("table_served_by_staff"));
            }
            let Some((session,)) = session else {
                return Ok(Err("ordering_closed"));
            };
            let sitting = new_id();
            tx.execute(
                sqlx::query(
                    "INSERT INTO retail.restaurant_sittings \
                       (organization_id, id, table_id, till_session_id, state, started_at, version) \
                     VALUES ($1, $2, $3, $4, 'waiting', clock_timestamp(), 1)",
                )
                .bind(organization)
                .bind(sitting)
                .bind(table)
                .bind(session),
            )
            .await?;
            sitting
        }
    };
    let Some(sitting) = lock_sitting(tx, sitting).await? else {
        return Ok(Err("sitting_closed"));
    };
    // Its first two orders at once: the second waited for the table's lock and
    // finds the phone the first made.
    let joined: Option<(Uuid, Uuid)> = tx
        .fetch_optional(
            sqlx::query_as(
                "SELECT id, sitting_id FROM retail.restaurant_guest_phones WHERE token_hash = $1",
            )
            .bind(token_hash.as_slice()),
        )
        .await?;
    if let Some((phone, at)) = joined {
        return Ok(if at == sitting.id {
            Ok((sitting, phone))
        } else {
            Err("sitting_closed")
        });
    }
    let phone = new_id();
    tx.execute(
        sqlx::query(
            "INSERT INTO retail.restaurant_guest_phones \
               (organization_id, id, sitting_id, token_hash, joined_at) \
             VALUES ($1, $2, $3, $4, clock_timestamp())",
        )
        .bind(organization)
        .bind(phone)
        .bind(sitting.id)
        .bind(token_hash.as_slice()),
    )
    .await?;
    Ok(Ok((sitting, phone)))
}

/// A phone's state: confirmed, blocked.
async fn phone_of(tx: &mut CommandTx<Retail>, phone: Uuid) -> Result<(bool, bool), sqlx::Error> {
    tx.fetch_optional(
        sqlx::query_as(
            "SELECT confirmed_at IS NOT NULL, blocked_at IS NOT NULL \
             FROM retail.restaurant_guest_phones WHERE id = $1",
        )
        .bind(phone),
    )
    .await?
    .ok_or(sqlx::Error::RowNotFound)
}

/// `send_guest_order` (V32, M3): what a guest's phone sends from its table.
/// `caller` is the phone when `token` has ordered before, else the code it
/// scanned. `scanned` is the working code sent with a used token, if any: one
/// for elsewhere means the guest moved, so nothing goes to their old table
/// (`other_table_code`); a replaced one is no code, and stops nobody. Keyed by
/// the order id the phone made (a v7 id), and the same id with other dishes,
/// or from another phone, is refused the same way. The server prices every
/// dish as the menu has it now.
///
/// A phone's first order waits for staff, and starts the table's sitting if
/// it has none; one from a phone they confirmed goes straight onto the
/// table's order and to the kitchen. Refused before the transaction:
/// `order_lines_invalid`, `quantity_invalid`, `note_invalid`,
/// `too_many_modifiers`, `modifier_repeated`, `too_many_answers`,
/// `answer_repeated`. Stored: `product_not_enabled`, `order_id_invalid`,
/// `code_not_found`, `table_code_required`, `ordering_closed` (off, or the
/// till isn't open), `table_served_by_staff`, `sitting_closed`,
/// `other_table_code`, `phone_blocked`, `order_waiting` (this phone's last one
/// still waits), `too_many_orders_waiting` (the table's, from phones not
/// confirmed: [`MAX_WAITING`]),
/// `order_has_bill`, `too_many_lines`, and [`price_line`]'s. Audited.
pub async fn send_guest_order(
    pool: &PgPool,
    caller: &GuestCaller,
    scanned: Option<GuestCode>,
    token: &GuestToken,
    correlation_id: &str,
    guest_order_id: Uuid,
    lines: Vec<GuestLine>,
) -> Result<Completed, CommandError> {
    let lines = check_lines(lines).map_err(CommandError::Refused)?;
    let key: IdempotencyKey = guest_order_id
        .to_string()
        .parse()
        .map_err(|_| CommandError::Refused(GuestRefusal::OrderIdInvalid.code()))?;
    let token_hash = token.hash();
    let mut request = token_hash.to_vec();
    request.extend_from_slice(canonical(&lines).as_bytes());
    let command = Command::new(
        "send_guest_order",
        key,
        Fingerprint::new(1, &request),
        correlation_id,
    );
    let caller = *caller;
    CommandTx::run_guest(pool, &caller, command, |tx: &mut CommandTx<Retail>| {
        let lines = lines.clone();
        Box::pin(async move { send(tx, caller, scanned, token_hash, guest_order_id, &lines).await })
    })
    .await
}

fn refuse(code: &'static str) -> Result<Decision, sqlx::Error> {
    Ok(Decision::Refuse { code })
}

/// Whether a working code is this sitting's table's, or its branch's for the
/// menu alone.
fn is_here(code: &GuestCode, sitting: &Sitting) -> bool {
    code.table_id()
        .map_or(code.branch_id() == sitting.branch, |table| {
            table == sitting.table
        })
}

async fn send(
    tx: &mut CommandTx<Retail>,
    caller: GuestCaller,
    scanned: Option<GuestCode>,
    token_hash: [u8; 32],
    guest_order: Uuid,
    lines: &[GuestLine],
) -> Result<Decision, sqlx::Error> {
    if let Some(refusal) = require_product(tx, Product::Restaurant).await? {
        return Ok(refusal);
    }
    let now_ms: i64 = tx
        .fetch_scalar(sqlx::query_scalar(
            "SELECT (extract(epoch FROM clock_timestamp()) * 1000)::bigint",
        ))
        .await?;
    if check_order_id(guest_order, now_ms).is_err() {
        return refuse(GuestRefusal::OrderIdInvalid.code());
    }
    let (sitting, phone) = match caller {
        GuestCaller::AtTable(code) => match sit_down(tx, &code, token_hash).await? {
            Ok(seated) => seated,
            Err(code) => return refuse(code),
        },
        GuestCaller::Seated(guest) => match lock_sitting(tx, guest.sitting_id()).await? {
            Some(sitting) => (sitting, guest.phone_id()),
            None => return refuse("sitting_closed"),
        },
    };
    if scanned.is_some_and(|code| !is_here(&code, &sitting)) {
        return refuse("other_table_code");
    }
    // Staff may have opened the table's order since this sitting began.
    if sitting.order.is_none() && table_is_busy(tx, sitting.table).await? {
        return refuse("table_served_by_staff");
    }
    let (confirmed, blocked) = phone_of(tx, phone).await?;
    if blocked {
        return refuse("phone_blocked");
    }
    // Switched off stops every table at once; changing the till moves only
    // new ones.
    if !sitting.session_open || ordering_till(tx, sitting.branch).await?.is_none() {
        return refuse("ordering_closed");
    }
    if let Some((_, status)) = sitting.order
        && check_open(status).is_err()
    {
        return refuse("order_has_bill");
    }
    let waits: bool = tx
        .fetch_scalar(
            sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM retail.restaurant_guest_orders \
                 WHERE guest_phone_id = $1 AND state = 'waiting')",
            )
            .bind(phone),
        )
        .await?;
    if waits {
        return refuse("order_waiting");
    }
    if !confirmed {
        // Under the sitting's lock, so two phones never take the last place.
        let waiting: i64 = tx
            .fetch_scalar(
                sqlx::query_scalar(
                    "SELECT count(*) FROM retail.restaurant_guest_orders \
                     WHERE sitting_id = $1 AND state = 'waiting'",
                )
                .bind(sitting.id),
            )
            .await?;
        if waiting >= MAX_WAITING {
            return refuse("too_many_orders_waiting");
        }
    }
    let organization = tx.organization_id().as_uuid();
    tx.execute(
        sqlx::query(
            "INSERT INTO retail.restaurant_guest_orders \
               (organization_id, id, sitting_id, guest_phone_id, state, line_count, sent_at, \
                version) \
             VALUES ($1, $2, $3, $4, 'waiting', $5, clock_timestamp(), 1)",
        )
        .bind(organization)
        .bind(guest_order)
        .bind(sitting.id)
        .bind(phone)
        .bind(i16::try_from(lines.len()).map_err(|_| sqlx::Error::Protocol("lines".into()))?),
    )
    .await?;
    for (no, line) in (1i16..).zip(lines) {
        let quantity = line.quantity as i32;
        let priced = match price_line(
            tx,
            sitting.branch,
            &sitting.currency,
            line.product,
            quantity,
            &line.modifiers,
            &line.options,
        )
        .await?
        {
            Ok(priced) => priced,
            Err(code) => return refuse(code),
        };
        let unit_price = match priced.unit_price() {
            Ok(price) => price,
            Err(code) => return refuse(code),
        };
        tx.execute(
            sqlx::query(
                "INSERT INTO retail.restaurant_guest_order_lines \
                   (organization_id, guest_order_id, line_no, product_ref, product_name, \
                    unit_price_minor, quantity, modifier_refs, option_refs, note) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)",
            )
            .bind(organization)
            .bind(guest_order)
            .bind(no)
            .bind(line.product)
            .bind(&priced.product_name)
            .bind(unit_price)
            .bind(quantity)
            .bind(&line.modifiers)
            .bind(&line.options)
            .bind(line.note.as_deref()),
        )
        .await?;
    }
    if confirmed
        && let Some((order, _)) = sitting.order
        && let Err(code) = accept(tx, &sitting, order, guest_order, None).await?
    {
        return refuse(code);
    }
    Ok(Decision::Commit {
        result: guest_order_shown(tx, guest_order).await?,
        audit: Audit::new("send_guest_order", "restaurant_guest_order", guest_order),
        events: vec![],
    })
}

/// `withdraw_guest_order` (V32, M3; asked for by Mwapsam 2 Jan 2027): a guest
/// takes back an order of their own phone's that staff haven't answered, also
/// while ordering is off. One already taken back is returned as it is. The
/// phone may order again. No user ends a sitting here, so one left with
/// nothing waiting stays for the next order, until its till or table closes
/// ([`close_idle`]). Stored: `product_not_enabled`, `guest_order_not_found`
/// (also another phone's), `guest_order_decided`. Audited.
pub async fn withdraw_guest_order(
    pool: &PgPool,
    guest: Guest,
    key: IdempotencyKey,
    correlation_id: &str,
    guest_order_id: Uuid,
) -> Result<Completed, CommandError> {
    let canonical = format!("{}|{guest_order_id}", guest.phone_id());
    let command = Command::new(
        "withdraw_guest_order",
        key,
        Fingerprint::new(1, canonical.as_bytes()),
        correlation_id,
    );
    CommandTx::run_guest(
        pool,
        &GuestCaller::Seated(guest),
        command,
        |tx: &mut CommandTx<Retail>| {
            Box::pin(async move {
                if let Some(refusal) = require_product(tx, Product::Restaurant).await? {
                    return Ok(refusal);
                }
                // Staff answer under the same lock, so one of them is first.
                lock_sitting(tx, guest.sitting_id()).await?;
                let state: Option<(String,)> = tx
                    .fetch_optional(
                        sqlx::query_as(
                            "SELECT state FROM retail.restaurant_guest_orders \
                             WHERE id = $1 AND guest_phone_id = $2 FOR UPDATE",
                        )
                        .bind(guest_order_id)
                        .bind(guest.phone_id()),
                    )
                    .await?;
                match state.as_ref().map(|(state,)| state.as_str()) {
                    None => return refuse("guest_order_not_found"),
                    Some("withdrawn") => {}
                    Some("waiting") => {
                        tx.execute(
                            sqlx::query(
                                "UPDATE retail.restaurant_guest_orders \
                                 SET state = 'withdrawn', decided_at = clock_timestamp(), \
                                     version = version + 1 \
                                 WHERE id = $1",
                            )
                            .bind(guest_order_id),
                        )
                        .await?;
                    }
                    Some(_) => return refuse("guest_order_decided"),
                }
                Ok(Decision::Commit {
                    result: guest_order_shown(tx, guest_order_id).await?,
                    audit: Audit::new(
                        "withdraw_guest_order",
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

type StoredLine = (i16, Uuid, String, i64, i32, Vec<Uuid>, Vec<Uuid>);

/// Takes a waiting guest order onto the table's open order and tells the
/// kitchen, all or nothing. Every dish goes on as the guest saw it:
/// `guest_order_changed` when one has since changed its name or price, and
/// [`price_line`]'s refusals when it can't be ordered any more, so staff
/// refuse it and the guest orders again. `too_many_lines` as for staff.
/// `staff` is who confirmed it, none for a phone they already had.
pub(super) async fn accept(
    tx: &mut CommandTx<Retail>,
    sitting: &Sitting,
    order: Uuid,
    guest_order: Uuid,
    staff: Option<Uuid>,
) -> Result<Result<(), &'static str>, sqlx::Error> {
    tx.execute(
        sqlx::query(
            "UPDATE retail.restaurant_guest_orders \
             SET state = 'accepted', decided_by_user_id = $2, decided_at = clock_timestamp(), \
                 version = version + 1 \
             WHERE id = $1",
        )
        .bind(guest_order)
        .bind(staff),
    )
    .await?;
    let lines: Vec<StoredLine> = tx
        .fetch_all(
            sqlx::query_as(
                "SELECT line_no, product_ref, product_name, unit_price_minor, quantity, \
                        modifier_refs, option_refs \
                 FROM retail.restaurant_guest_order_lines \
                 WHERE guest_order_id = $1 ORDER BY line_no",
            )
            .bind(guest_order),
        )
        .await?;
    for (no, product, name, unit_price, quantity, modifiers, options) in lines {
        let (branch, currency) = (sitting.branch, &sitting.currency);
        let line = match price_line(
            tx, branch, currency, product, quantity, &modifiers, &options,
        )
        .await?
        {
            Ok(line) => line,
            Err(code) => return Ok(Err(code)),
        };
        if line.product_name != name || line.unit_price() != Ok(unit_price) {
            return Ok(Err("guest_order_changed"));
        }
        let next = next_record(tx, order).await?;
        if let Err(refusal) = next.check_room() {
            return Ok(Err(refusal.code()));
        }
        record_line(
            tx,
            order,
            next.seq,
            next.line_no,
            "add",
            &line,
            Some(quantity),
            None,
            Recorder::Guest {
                order: guest_order,
                line_no: no,
            },
        )
        .await?;
    }
    restaurant_kitchen::send_guest_order(tx, order, sitting.session, sitting.branch, guest_order)
        .await?;
    Ok(Ok(()))
}

/// Refuses every order waiting in a locked sitting, and says how many.
pub(super) async fn refuse_waiting(
    tx: &mut CommandTx<Retail>,
    sitting: Uuid,
    user: Uuid,
    reason: &str,
) -> Result<u64, sqlx::Error> {
    tx.execute(
        sqlx::query(
            "UPDATE retail.restaurant_guest_orders \
             SET state = 'refused', refuse_reason = $3, decided_by_user_id = $2, \
                 decided_at = clock_timestamp(), version = version + 1 \
             WHERE sitting_id = $1 AND state = 'waiting'",
        )
        .bind(sitting)
        .bind(user)
        .bind(reason),
    )
    .await
}

/// Closes a locked sitting. Orders still waiting in it are refused for the
/// same reason.
pub(super) async fn close(
    tx: &mut CommandTx<Retail>,
    sitting: Uuid,
    user: Uuid,
    reason: &str,
) -> Result<(), sqlx::Error> {
    refuse_waiting(tx, sitting, user, reason).await?;
    tx.execute(
        sqlx::query(
            "UPDATE retail.restaurant_sittings \
             SET state = 'closed', closed_by_user_id = $2, closed_at = clock_timestamp(), \
                 close_reason = $3, version = version + 1 \
             WHERE id = $1",
        )
        .bind(sitting)
        .bind(user)
        .bind(reason),
    )
    .await?;
    Ok(())
}

/// Ends the sittings with nothing waiting and no order, left by guests who
/// took their orders back, of a till session or a table (`place`) that closes:
/// one that outlived its session would take no order at that table again. The
/// caller holds `place`, so none gets an order meanwhile.
pub(super) async fn close_idle(
    tx: &mut CommandTx<Retail>,
    place: Uuid,
    user: Uuid,
) -> Result<(), sqlx::Error> {
    tx.execute(
        sqlx::query(
            "UPDATE retail.restaurant_sittings s \
             SET state = 'closed', closed_by_user_id = $2, closed_at = clock_timestamp(), \
                 close_reason = 'Nothing was waiting', version = version + 1 \
             WHERE (s.till_session_id = $1 OR s.table_id = $1) AND s.state = 'waiting' \
               AND NOT EXISTS (SELECT 1 FROM retail.restaurant_guest_orders g \
                               WHERE g.organization_id = s.organization_id \
                                 AND g.sitting_id = s.id AND g.state = 'waiting')",
        )
        .bind(place)
        .bind(user),
    )
    .await?;
    Ok(())
}

/// Ends the sitting of an order just paid or cancelled, if guests sat there:
/// its phones order no more, and the next scan starts a new one. The caller
/// holds the order.
pub(super) async fn close_sitting_of(
    tx: &mut CommandTx<Retail>,
    order: Uuid,
    user: Uuid,
    reason: &str,
) -> Result<(), sqlx::Error> {
    let sitting: Option<(Uuid,)> = tx
        .fetch_optional(
            sqlx::query_as(
                "SELECT id FROM retail.restaurant_sittings \
                 WHERE order_id = $1 AND state = 'open' FOR UPDATE",
            )
            .bind(order),
        )
        .await?;
    match sitting {
        Some((sitting,)) => close(tx, sitting, user, reason).await,
        None => Ok(()),
    }
}

/// `hold_guest_share` (V32, M2 and M3): a guest holds what they will pay of
/// their own table's bill, for 10 minutes, as staff do with
/// [`super::make_bill_share`]. It pays nothing: staff record the payment. Each
/// phone holds one at a time. Stored: `product_not_enabled`, `sitting_closed`,
/// `phone_blocked`, `phone_not_confirmed`, `bill_not_found` (none made yet),
/// `share_already_held` and that command's. Audited.
pub async fn hold_guest_share(
    pool: &PgPool,
    guest: Guest,
    key: IdempotencyKey,
    correlation_id: &str,
    what: ShareRequest,
    split_enabled: bool,
) -> Result<Completed, CommandError> {
    what.check()
        .map_err(|refusal| CommandError::Refused(refusal.code()))?;
    let canonical = format!("{}|{}", guest.phone_id(), what.canonical());
    let command = Command::new(
        "hold_guest_share",
        key,
        Fingerprint::new(1, canonical.as_bytes()),
        correlation_id,
    );
    CommandTx::run_guest(
        pool,
        &GuestCaller::Seated(guest),
        command,
        |tx: &mut CommandTx<Retail>| {
            let what = what.clone();
            Box::pin(async move {
                if let Some(refusal) = require_product(tx, Product::Restaurant).await? {
                    return Ok(refusal);
                }
                let bill: Option<(String, Option<Uuid>, Option<Uuid>)> = tx
                    .fetch_optional(
                        sqlx::query_as(
                            "SELECT s.state, b.id, b.till_id FROM retail.restaurant_sittings s \
                             LEFT JOIN retail.restaurant_bills b \
                               ON b.organization_id = s.organization_id \
                              AND b.order_id = s.order_id AND b.status <> 'voided' \
                             WHERE s.id = $1 ORDER BY b.status = 'open' DESC, b.part_no LIMIT 1",
                        )
                        .bind(guest.sitting_id()),
                    )
                    .await?;
                let (bill_id, till) = match bill {
                    Some((state, _, _)) if state == "closed" => return refuse("sitting_closed"),
                    Some((_, Some(bill), Some(till))) => (bill, till),
                    _ => return refuse("bill_not_found"),
                };
                match phone_of(tx, guest.phone_id()).await? {
                    (_, true) => return refuse("phone_blocked"),
                    (false, _) => return refuse("phone_not_confirmed"),
                    (true, false) => {}
                }
                let maker = ShareMaker::Guest {
                    phone: guest.phone_id(),
                };
                let share = match make_share(tx, till, bill_id, maker, &what, split_enabled).await?
                {
                    Ok(share) => share,
                    Err(code) => return refuse(code),
                };
                let text: String = tx
                    .fetch_scalar(
                        sqlx::query_scalar(
                            "SELECT json_build_object( \
                               'share_id', s.id, 'bill_id', s.bill_id, 'kind', s.kind, \
                               'state', s.state, 'currency', s.currency::text, \
                               'amount_minor', s.amount_minor, \
                               'held_until', to_char(s.held_until AT TIME ZONE 'UTC', \
                                                     'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'))::text \
                             FROM retail.restaurant_bill_shares s WHERE s.id = $1",
                        )
                        .bind(share),
                    )
                    .await?;
                Ok(Decision::Commit {
                    result: parse(&text)?,
                    audit: Audit::new("hold_guest_share", "restaurant_bill_share", share),
                    events: vec![],
                })
            })
        },
    )
    .await
}

/// The menu a code opens, with the table's name and whether its guests can
/// order now: `open`, `closed`, `menu_only`, or `served_by_staff` while
/// staff have the table's order. Dishes as they are sold today, with their
/// prices; no stock and nothing about the business but its name. Refused
/// `product_not_enabled`, `code_not_found` and `guest_menu_off`.
pub async fn read_guest_menu(pool: &PgPool, code: &GuestCode) -> Result<Value, CommandError> {
    let mut tx = ReadTx::<Retail>::begin_guest(pool, &GuestCaller::AtTable(*code)).await?;
    require_product_for_read(&mut tx, Product::Restaurant).await?;
    let found: Option<(String, Option<String>, String)> = tx
        .fetch_optional(
            sqlx::query_as(
                "SELECT COALESCE(s.mode, 'off'), t.name, \
                        CASE WHEN c.table_id IS NULL OR s.mode <> 'order' THEN 'menu_only' \
                             WHEN live.order_id IS NULL AND EXISTS ( \
                                    SELECT 1 FROM retail.restaurant_orders o \
                                     WHERE o.organization_id = c.organization_id \
                                       AND o.table_id = c.table_id \
                                       AND o.status IN ('open', 'billed')) THEN 'served_by_staff' \
                             WHEN ts.state = 'open' THEN 'open' ELSE 'closed' END \
                 FROM retail.restaurant_table_codes c \
                 LEFT JOIN retail.restaurant_tables t \
                   ON t.organization_id = c.organization_id AND t.id = c.table_id \
                 LEFT JOIN retail.restaurant_guest_settings s \
                   ON s.organization_id = c.organization_id AND s.branch_ref = c.branch_ref \
                 LEFT JOIN retail.restaurant_sittings live \
                   ON live.organization_id = c.organization_id AND live.table_id = c.table_id \
                  AND live.state <> 'closed' \
                 LEFT JOIN retail.till_sessions ts \
                   ON ts.organization_id = c.organization_id AND ts.state <> 'closed' \
                  AND CASE WHEN live.id IS NULL THEN ts.till_id = s.till_id \
                           ELSE ts.id = live.till_session_id END \
                 WHERE c.id = $1 AND c.status = 'active' \
                   AND (t.id IS NULL OR t.status = 'active')",
            )
            .bind(code.id()),
        )
        .await?;
    let Some((mode, table_name, ordering)) = found else {
        return Err(CommandError::Refused("code_not_found"));
    };
    if mode == "off" {
        return Err(CommandError::Refused("guest_menu_off"));
    }
    let (text,): (String,) = tx
        .fetch_optional(
            sqlx::query_as(
                "SELECT json_build_object( \
                   'business_name', (SELECT COALESCE(trading_name, legal_name) \
                                       FROM shared.organization_v1), \
                   'groups', COALESCE((SELECT json_agg(json_build_object( \
                        'group_id', g.id, 'name', g.name) ORDER BY g.position, lower(g.name), g.id) \
                      FROM retail.restaurant_menu_groups g WHERE g.status = 'active'), \
                      '[]'::json), \
                   'dishes', COALESCE((SELECT json_agg(json_build_object( \
                        'product_id', p.id, 'name', p.name, \
                        'unit_price_minor', p.unit_price_minor, 'currency', p.currency::text, \
                        'group_id', g.id, \
                        'off_today', EXISTS (SELECT 1 FROM retail.restaurant_menu_absences a \
                            WHERE a.branch_ref = $1 AND a.product_ref = p.id AND a.ended_at IS NULL \
                              AND a.day = (clock_timestamp() AT TIME ZONE 'Africa/Lusaka')::date), \
                        'choice_ids', COALESCE((SELECT json_agg(c.id ORDER BY ic.position) \
                             FROM retail.restaurant_menu_item_choices ic \
                             JOIN retail.restaurant_choices c \
                               ON c.organization_id = ic.organization_id AND c.id = ic.choice_id \
                            WHERE ic.product_ref = p.id AND c.status = 'active'), '[]'::json)) \
                        ORDER BY i.position NULLS LAST, lower(p.name), p.id) \
                      FROM retail.products p \
                      LEFT JOIN retail.restaurant_menu_items i \
                        ON i.organization_id = p.organization_id AND i.product_ref = p.id \
                      LEFT JOIN retail.restaurant_menu_groups g \
                        ON g.organization_id = i.organization_id AND g.id = i.group_id \
                       AND g.status = 'active' \
                      WHERE p.active), '[]'::json), \
                   'choices', COALESCE((SELECT json_agg(json_build_object( \
                        'choice_id', c.id, 'name', c.name, \
                        'options', (SELECT json_agg(json_build_object( \
                             'option_id', o.id, 'name', o.name, \
                             'price_change_minor', o.price_change_minor) ORDER BY o.position, o.id) \
                           FROM retail.restaurant_choice_options o \
                          WHERE o.organization_id = c.organization_id AND o.choice_id = c.id \
                            AND o.status = 'active')) ORDER BY lower(c.name), c.id) \
                      FROM retail.restaurant_choices c WHERE c.status = 'active'), '[]'::json), \
                   'modifiers', COALESCE((SELECT json_agg(json_build_object( \
                        'modifier_id', m.id, 'name', m.name, \
                        'price_change_minor', m.price_change_minor) ORDER BY lower(m.name), m.id) \
                      FROM retail.restaurant_modifiers m WHERE m.status = 'active'), \
                      '[]'::json))::text",
            )
            .bind(code.branch_id()),
        )
        .await?
        .ok_or(CommandError::Database(sqlx::Error::RowNotFound))?;
    tx.finish().await?;
    let mut menu = parse(&text).map_err(CommandError::Database)?;
    menu["table_name"] = json!(table_name);
    menu["ordering"] = json!(ordering);
    Ok(menu)
}

/// What a guest's phone shows of its own sitting: whether staff confirmed it,
/// this phone's orders, and the table's bills once there are any (one, or each
/// part staff split it into), with what is still owed on each and which shares
/// are this phone's. Nothing of who paid or how. The bills are shown only to a
/// phone staff confirmed and haven't blocked: anyone with the code can send an
/// order, and that alone shows them nothing of the table's.
/// A closed sitting is still readable, so the guest sees it ended.
/// Refused `product_not_enabled`.
pub async fn read_guest_sitting(pool: &PgPool, guest: Guest) -> Result<Value, CommandError> {
    let mut tx = ReadTx::<Retail>::begin_guest(pool, &GuestCaller::Seated(guest)).await?;
    require_product_for_read(&mut tx, Product::Restaurant).await?;
    let (text,): (String,) = tx
        .fetch_optional(
            sqlx::query_as(concat!(
                "SELECT json_build_object( \
                   'sitting_id', s.id, \
                   'table_name', t.name, \
                   'state', s.state, \
                   'confirmed', p.confirmed_at IS NOT NULL, \
                   'blocked', p.blocked_at IS NOT NULL, \
                   'orders', COALESCE((SELECT json_agg(",
                guest_order_json!(),
                " ORDER BY g.sent_at, g.id)",
                guest_orders_from!(),
                "WHERE g.guest_phone_id = p.id), '[]'::json), \
                   'bills', CASE WHEN p.confirmed_at IS NULL OR p.blocked_at IS NOT NULL \
                                 THEN '[]'::json ELSE COALESCE((SELECT json_agg(json_build_object( \
                        'bill_id', b.id, \
                        'status', b.status, \
                        'currency', b.currency::text, \
                        'total_minor', b.total_minor, \
                        'remaining_minor', b.total_minor - COALESCE((SELECT sum(bt.amount_minor) \
                             FROM retail.restaurant_bill_tenders bt WHERE bt.bill_id = b.id), 0), \
                        'lines', COALESCE((SELECT json_agg(json_build_object( \
                             'line_no', l.line_no, 'product_name', l.product_name, \
                             'unit_price_minor', l.unit_price_minor, 'quantity', l.quantity) \
                             ORDER BY l.line_no) \
                           FROM retail.restaurant_bill_lines l WHERE l.bill_id = b.id), \
                           '[]'::json), \
                        'shares', COALESCE((SELECT json_agg(json_build_object( \
                             'share_id', bs.id, 'kind', bs.kind, 'state', bs.state, \
                             'amount_minor', bs.amount_minor, \
                             'mine', bs.guest_phone_id IS NOT DISTINCT FROM p.id, \
                             'held_until', to_char(bs.held_until AT TIME ZONE 'UTC', \
                                                   'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'), \
                             'items', COALESCE((SELECT json_agg(json_build_object( \
                                  'line_no', si.line_no, 'unit_no', si.unit_no, \
                                  'amount_minor', si.amount_minor) ORDER BY si.line_no, si.unit_no) \
                                FROM retail.restaurant_bill_share_items si \
                                WHERE si.share_id = bs.id), '[]'::json)) \
                             ORDER BY bs.created_at, bs.id) \
                           FROM retail.restaurant_bill_shares bs \
                           WHERE bs.bill_id = b.id AND bs.state <> 'released'), '[]'::json)) \
                        ORDER BY b.part_no) \
                      FROM retail.restaurant_bills b \
                      WHERE b.organization_id = s.organization_id AND b.order_id = s.order_id \
                        AND b.status <> 'voided'), '[]'::json) END)::text \
                 FROM retail.restaurant_guest_phones p \
                 JOIN retail.restaurant_sittings s \
                   ON s.organization_id = p.organization_id AND s.id = p.sitting_id \
                 JOIN retail.restaurant_tables t \
                   ON t.organization_id = s.organization_id AND t.id = s.table_id \
                 WHERE p.id = $1"
            ))
            .bind(guest.phone_id()),
        )
        .await?
        .ok_or(CommandError::Database(sqlx::Error::RowNotFound))?;
    tx.finish().await?;
    parse(&text).map_err(CommandError::Database)
}
