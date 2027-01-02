//! Restaurant open orders (04 §8.4; V5, decided by Mwapsam 26 Dec 2026): an
//! order is the work, a bill (a later slice) is the money. A cashier opens an
//! order at their till, in its open till session, at one table or none; any
//! cashier at that till adds lines, changes quantities and removes lines; the
//! opener cancels it with a reason. Lines are only ever added to as records
//! (R3): each change is a new record and the order shows the latest state of
//! each line. Every command first checks the organization runs Restaurant
//! (POS-26). A line carries up to 10 modifiers from the organization's list,
//! each priced as the list had it then; a new record changes them, and a
//! quantity change keeps them. It answers each question its dish asks (V33,
//! [`super::restaurant_menu`]), kept and changed the same way. An Owner or Manager may also cancel from the
//! workspace with a member token (27 Dec 2026); lines change only at the
//! till. A cancel tells the kitchen when it has seen the order.
//!
//! A table whose guests order by phone (V32, M3) is served from every till of
//! its branch: [`served_at`]. Only its own till cancels it.
//!
//! Lock order (TX-6): the till session, then the table (only to open), then
//! the order, then its guests' sitting (`restaurant_guest.rs`).
//! A line's answers then share the menu's lock.

use scanpay_tx::{
    Audit, Cashier, Command, CommandError, CommandTx, Completed, Decision, Fingerprint, ReadTx,
    SignedIn, Terminal, domain::Retail,
};
use scanpay_types::{IdempotencyKey, Product};
use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

use super::decider::{Decider, disconnected_till};
use super::organization_product::{require_product, require_product_for_read};
use super::restaurant_guest::close_sitting_of;
use super::restaurant_kitchen::tell_kitchen_cancelled;
use super::restaurant_menu::{is_off_today, offered, share_menu};
use crate::domain::restaurant_kitchen::check_cut;
use crate::domain::restaurant_menu::{Answer, answer, check_option_ids};
use crate::domain::restaurant_modifier::{check_modifier_ids, unit_price_with};
use crate::domain::restaurant_order::{
    OrderRefusal, OrderStatus, cancel_reason, check_may_cancel, check_open, check_order_id,
    check_quantity, check_room_for_a_line,
};

const CREATE: &str = "sale.create";

/// The highest line number an order ever uses. Removed lines keep their
/// numbers, so an order with a lot of churn can reach it before it has 200
/// lines at once.
const LAST_LINE_NO: i16 = 1000;

/// Whether the till `$till` serves order `o` of session `ts`: its own till
/// does, and, for a table that orders by phone (V32, M3), every till of the
/// branch. Its bill is still paid only at its own.
macro_rules! served_at {
    ($till:literal) => {
        concat!(
            "(ts.till_id = ",
            $till,
            " OR (EXISTS (SELECT 1 FROM retail.restaurant_sittings gs \
                           WHERE gs.organization_id = o.organization_id AND gs.order_id = o.id) \
                  AND ts.branch_ref = (SELECT b.branch_ref FROM retail.tills b WHERE b.id = ",
            $till,
            ")))"
        )
    };
}
pub(super) use served_at;

/// The latest record of each line, without the removed ones.
macro_rules! active_lines {
    () => {
        "(SELECT DISTINCT ON (line_no) * FROM retail.restaurant_order_lines \
           WHERE organization_id = o.organization_id AND order_id = o.id \
           ORDER BY line_no, seq DESC) l"
    };
}

/// The modifiers (`mm`) and answers (`cc`) on each record `l`: what they add
/// to a unit, and the list.
macro_rules! line_extras {
    () => {
        " CROSS JOIN LATERAL (SELECT COALESCE(sum(m.price_change_minor), 0)::bigint AS changes, \
             COALESCE(json_agg(json_build_object( \
               'modifier_id', m.modifier_ref, \
               'name', m.modifier_name, \
               'price_change_minor', m.price_change_minor) ORDER BY m.position), '[]'::json) \
               AS list \
           FROM retail.restaurant_order_line_modifiers m \
           WHERE m.organization_id = l.organization_id AND m.order_id = l.order_id \
             AND m.seq = l.seq) mm \
           CROSS JOIN LATERAL (SELECT COALESCE(sum(c.price_change_minor), 0)::bigint AS changes, \
             COALESCE(json_agg(json_build_object( \
               'choice_id', c.choice_ref, \
               'name', c.choice_name, \
               'option_id', c.option_ref, \
               'option_name', c.option_name, \
               'price_change_minor', c.price_change_minor) ORDER BY c.position), '[]'::json) \
               AS list \
           FROM retail.restaurant_order_line_choices c \
           WHERE c.organization_id = l.organization_id AND c.order_id = l.order_id \
             AND c.seq = l.seq) cc"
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
                           'base_price_minor', l.unit_price_minor, \
                           'unit_price_minor', l.unit_price_minor + mm.changes + cc.changes, \
                           'quantity', l.quantity, \
                           'modifiers', mm.list, \
                           'choices', cc.list) ORDER BY l.line_no) \
                         FROM ",
            active_lines!(),
            line_extras!(),
            " WHERE l.action <> 'remove'), '[]'::json), \
               'total_minor', COALESCE((SELECT sum((l.unit_price_minor + mm.changes + cc.changes) \
                                                   * l.quantity)::bigint \
                         FROM ",
            active_lines!(),
            line_extras!(),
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

/// Locks the order for this till (`order_not_found` for one another till
/// serves or another organization's) and says who opened it and whether it is
/// open.
struct LockedOrder {
    status: OrderStatus,
    opener: Uuid,
    session_currency: String,
    branch: Uuid,
    /// Whether this is the order's own till, and not one that only serves it.
    own_till: bool,
}

async fn lock_order(
    tx: &mut CommandTx<Retail>,
    till: Uuid,
    order: Uuid,
) -> Result<Option<LockedOrder>, sqlx::Error> {
    let row: Option<(String, Uuid, String, Uuid, bool)> = tx
        .fetch_optional(
            sqlx::query_as(concat!(
                "SELECT o.status, o.created_by_user_id, ts.currency::text, ts.branch_ref, \
                        ts.till_id = $2 \
                 FROM retail.restaurant_orders o \
                 JOIN retail.till_sessions ts \
                   ON ts.id = o.till_session_id AND ts.organization_id = o.organization_id \
                 WHERE o.id = $1 AND ",
                served_at!("$2"),
                " FOR UPDATE OF o"
            ))
            .bind(order)
            .bind(till),
        )
        .await?;
    let Some((status, opener, session_currency, branch, own_till)) = row else {
        return Ok(None);
    };
    let status = OrderStatus::parse(&status)
        .map_err(|_| sqlx::Error::Protocol("an order has an unknown status".into()))?;
    Ok(Some(LockedOrder {
        status,
        opener,
        session_currency,
        branch,
        own_till,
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

/// One modifier on a line, as the list had it when chosen.
pub(super) type ChosenModifier = (Uuid, String, i64);

/// The latest record of a line that has not been removed, or the line about
/// to be added: its product as it was added, its quantity, its modifiers and
/// its answers.
pub(super) struct LineNow {
    pub(super) product_ref: Uuid,
    pub(super) product_name: String,
    unit_price_minor: i64,
    pub(super) quantity: i32,
    modifiers: Vec<ChosenModifier>,
    answers: Vec<Answer>,
}

async fn line_now(
    tx: &mut CommandTx<Retail>,
    order: Uuid,
    line_no: i16,
) -> Result<Option<LineNow>, sqlx::Error> {
    let row: Option<(Uuid, String, i64, Option<i32>, String, i32)> = tx
        .fetch_optional(
            sqlx::query_as(
                "SELECT product_ref, product_name, unit_price_minor, quantity, action, seq \
                 FROM retail.restaurant_order_lines \
                 WHERE order_id = $1 AND line_no = $2 ORDER BY seq DESC LIMIT 1",
            )
            .bind(order)
            .bind(line_no),
        )
        .await?;
    let Some((product_ref, product_name, unit_price_minor, quantity, action, seq)) = row else {
        return Ok(None);
    };
    if action == "remove" {
        return Ok(None);
    }
    let modifiers: Vec<ChosenModifier> = tx
        .fetch_all(
            sqlx::query_as(
                "SELECT modifier_ref, modifier_name, price_change_minor \
                 FROM retail.restaurant_order_line_modifiers \
                 WHERE order_id = $1 AND seq = $2 ORDER BY position",
            )
            .bind(order)
            .bind(seq),
        )
        .await?;
    let answers: Vec<(Uuid, Uuid, String, String, i64)> = tx
        .fetch_all(
            sqlx::query_as(
                "SELECT choice_ref, option_ref, choice_name, option_name, price_change_minor \
                 FROM retail.restaurant_order_line_choices \
                 WHERE order_id = $1 AND seq = $2 ORDER BY position",
            )
            .bind(order)
            .bind(seq),
        )
        .await?;
    let answers = answers
        .into_iter()
        .map(
            |(choice, option, choice_name, option_name, price_change_minor)| Answer {
                choice,
                option,
                choice_name,
                option_name,
                price_change_minor,
            },
        )
        .collect();
    Ok(Some(LineNow {
        product_ref,
        product_name,
        unit_price_minor,
        quantity: quantity
            .ok_or_else(|| sqlx::Error::Protocol("a live line has no quantity".into()))?,
        modifiers,
        answers,
    }))
}

/// The active modifiers `ids` of the list, in the order given, or
/// `modifier_not_found` (also a retired one or another organization's).
async fn chosen_modifiers(
    tx: &mut CommandTx<Retail>,
    ids: &[Uuid],
) -> Result<Result<Vec<ChosenModifier>, &'static str>, sqlx::Error> {
    if ids.is_empty() {
        return Ok(Ok(Vec::new()));
    }
    let found: Vec<ChosenModifier> = tx
        .fetch_all(
            sqlx::query_as(
                "SELECT id, name, price_change_minor FROM retail.restaurant_modifiers \
                 WHERE id = ANY($1) AND status = 'active'",
            )
            .bind(ids),
        )
        .await?;
    let ordered: Option<Vec<ChosenModifier>> = ids
        .iter()
        .map(|id| found.iter().find(|m| m.0 == *id).cloned())
        .collect();
    Ok(ordered.ok_or("modifier_not_found"))
}

impl LineNow {
    /// A unit with its modifiers and answers is within K1,000,000, or
    /// `unit_price_too_high`.
    fn check_price(&self) -> Result<(), &'static str> {
        self.unit_price().map(|_| ())
    }

    /// One unit with its modifiers and answers.
    pub(super) fn unit_price(&self) -> Result<i64, &'static str> {
        let changes: Vec<i64> = self
            .modifiers
            .iter()
            .map(|m| m.2)
            .chain(self.answers.iter().map(|a| a.price_change_minor))
            .collect();
        unit_price_with(self.unit_price_minor, &changes).map_err(|refusal| refusal.code())
    }
}

fn ids_canonical(ids: &[Uuid]) -> String {
    ids.iter()
        .map(Uuid::to_string)
        .collect::<Vec<_>>()
        .join(",")
}

/// Who is acting, copied out of the cashier so a handler owns it.
#[derive(Clone, Copy)]
pub(super) struct Actor {
    pub(super) user: Uuid,
    device: Uuid,
    session: Uuid,
}

/// Who a line record is by: staff at a till, or a guest's order and its line
/// (V32, M3).
#[derive(Clone, Copy)]
pub(super) enum Recorder {
    Staff(Actor),
    Guest { order: Uuid, line_no: i16 },
}

impl Actor {
    pub(super) fn of(cashier: &Cashier) -> Self {
        Self {
            user: cashier.user_id(),
            device: cashier.device_id(),
            session: cashier.cashier_session_id(),
        }
    }
}

pub(super) struct NextRecord {
    pub(super) seq: i32,
    pub(super) line_no: i16,
    active: i64,
}

impl NextRecord {
    /// Whether the order takes another line, or `too_many_lines`.
    pub(super) fn check_room(&self) -> Result<(), OrderRefusal> {
        check_room_for_a_line(self.active as usize)?;
        if self.line_no > LAST_LINE_NO {
            return Err(OrderRefusal::TooManyLines);
        }
        Ok(())
    }
}

pub(super) async fn next_record(
    tx: &mut CommandTx<Retail>,
    order: Uuid,
) -> Result<NextRecord, sqlx::Error> {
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
pub(super) async fn record_line(
    tx: &mut CommandTx<Retail>,
    order: Uuid,
    seq: i32,
    line_no: i16,
    action: &'static str,
    line: &LineNow,
    quantity: Option<i32>,
    reason: Option<&str>,
    recorder: Recorder,
) -> Result<(), sqlx::Error> {
    let organization = tx.organization_id().as_uuid();
    let (staff, guest) = match recorder {
        Recorder::Staff(actor) => (Some(actor), None),
        Recorder::Guest { order, line_no } => (None, Some((order, line_no))),
    };
    tx.execute(
        sqlx::query(
            "INSERT INTO retail.restaurant_order_lines \
               (organization_id, order_id, seq, line_no, action, product_ref, product_name, \
                unit_price_minor, quantity, recorded_by_user_id, device_ref, \
                cashier_session_ref, reason, guest_order_id, guest_line_no, recorded_at) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, \
                     clock_timestamp())",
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
        .bind(staff.map(|actor| actor.user))
        .bind(staff.map(|actor| actor.device))
        .bind(staff.map(|actor| actor.session))
        .bind(reason)
        .bind(guest.map(|(order, _)| order))
        .bind(guest.map(|(_, line_no)| line_no)),
    )
    .await?;
    if action != "remove" && !line.modifiers.is_empty() {
        let positions: Vec<i16> = (1..).take(line.modifiers.len()).collect();
        let ids: Vec<Uuid> = line.modifiers.iter().map(|m| m.0).collect();
        let names: Vec<String> = line.modifiers.iter().map(|m| m.1.clone()).collect();
        let changes: Vec<i64> = line.modifiers.iter().map(|m| m.2).collect();
        tx.execute(
            sqlx::query(
                "INSERT INTO retail.restaurant_order_line_modifiers \
                   (organization_id, order_id, seq, position, modifier_ref, modifier_name, \
                    price_change_minor) \
                 SELECT $1, $2, $3, x.position, x.id, x.name, x.change \
                 FROM unnest($4::smallint[], $5::uuid[], $6::text[], $7::bigint[]) \
                      AS x(position, id, name, change)",
            )
            .bind(organization)
            .bind(order)
            .bind(seq)
            .bind(&positions)
            .bind(&ids)
            .bind(&names)
            .bind(&changes),
        )
        .await?;
    }
    if action != "remove" && !line.answers.is_empty() {
        let positions: Vec<i16> = (1..).take(line.answers.len()).collect();
        let choices: Vec<Uuid> = line.answers.iter().map(|a| a.choice).collect();
        let options: Vec<Uuid> = line.answers.iter().map(|a| a.option).collect();
        let choice_names: Vec<&str> = line.answers.iter().map(|a| &*a.choice_name).collect();
        let option_names: Vec<&str> = line.answers.iter().map(|a| &*a.option_name).collect();
        let changes: Vec<i64> = line.answers.iter().map(|a| a.price_change_minor).collect();
        tx.execute(
            sqlx::query(
                "INSERT INTO retail.restaurant_order_line_choices \
                   (organization_id, order_id, seq, position, choice_ref, option_ref, \
                    choice_name, option_name, price_change_minor) \
                 SELECT $1, $2, $3, x.position, x.choice, x.option, x.choice_name, \
                        x.option_name, x.change \
                 FROM unnest($4::smallint[], $5::uuid[], $6::uuid[], $7::text[], $8::text[], \
                             $9::bigint[]) \
                      AS x(position, choice, option, choice_name, option_name, change)",
            )
            .bind(organization)
            .bind(order)
            .bind(seq)
            .bind(&positions)
            .bind(&choices)
            .bind(&options)
            .bind(&choice_names)
            .bind(&option_names)
            .bind(&changes),
        )
        .await?;
    }
    Ok(())
}

/// Writes a new open order in a session the caller holds locked, with the
/// session's next call number.
pub(super) async fn insert_open_order(
    tx: &mut CommandTx<Retail>,
    order_id: Uuid,
    session_id: Uuid,
    table_id: Option<Uuid>,
    actor: Actor,
) -> Result<(), sqlx::Error> {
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
    Ok(())
}

/// Whether the table has an open or billed order. Read under the table's lock.
pub(super) async fn table_is_busy(
    tx: &mut CommandTx<Retail>,
    table: Uuid,
) -> Result<bool, sqlx::Error> {
    tx.fetch_scalar(
        sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM retail.restaurant_orders \
             WHERE table_id = $1 AND status IN ('open', 'billed'))",
        )
        .bind(table),
    )
    .await
}

/// A line of `product` as the menu has it now, or why it can't be ordered:
/// `product_not_found`, `product_inactive`, `currency_mismatch`,
/// `dish_off_today` (in `branch`), `modifier_not_found`, `option_not_found`,
/// `answer_repeated`, `choice_required`, `unit_price_too_high`.
pub(super) async fn price_line(
    tx: &mut CommandTx<Retail>,
    branch: Uuid,
    currency: &str,
    product: Uuid,
    quantity: i32,
    modifiers: &[Uuid],
    options: &[Uuid],
) -> Result<Result<LineNow, &'static str>, sqlx::Error> {
    let found: Option<(String, i64, String, bool)> = tx
        .fetch_optional(
            sqlx::query_as(
                "SELECT name, unit_price_minor, currency::text, active \
                 FROM retail.products WHERE id = $1",
            )
            .bind(product),
        )
        .await?;
    let Some((product_name, unit_price_minor, product_currency, active)) = found else {
        return Ok(Err("product_not_found"));
    };
    if !active {
        return Ok(Err("product_inactive"));
    }
    if product_currency != currency {
        return Ok(Err("currency_mismatch"));
    }
    share_menu(tx).await?;
    if is_off_today(tx, branch, product).await? {
        return Ok(Err("dish_off_today"));
    }
    let modifiers = match chosen_modifiers(tx, modifiers).await? {
        Ok(chosen) => chosen,
        Err(code) => return Ok(Err(code)),
    };
    let answers = match answer(&offered(tx, product).await?, options) {
        Ok(answers) => answers,
        Err(refusal) => return Ok(Err(refusal.code())),
    };
    let line = LineNow {
        product_ref: product,
        product_name,
        unit_price_minor,
        quantity,
        modifiers,
        answers,
    };
    Ok(line.check_price().map(|()| line))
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
                    if table_is_busy(tx, table).await? {
                        return refuse("table_has_open_order");
                    }
                }
                insert_open_order(tx, order_id, session_id, table_id, actor).await?;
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

/// `add_order_line` (V5) with no modifier: see
/// [`add_order_line_with_modifiers`].
pub async fn add_order_line(
    pool: &PgPool,
    cashier: &Cashier,
    key: IdempotencyKey,
    correlation_id: &str,
    order_id: Uuid,
    product_id: Uuid,
    quantity: u32,
) -> Result<Completed, CommandError> {
    add_order_line_with_modifiers(
        pool,
        cashier,
        key,
        correlation_id,
        order_id,
        product_id,
        quantity,
        &[],
    )
    .await
}

/// `add_order_line` (V5) that answers no question: see
/// [`add_order_line_with_choices`].
#[allow(clippy::too_many_arguments)]
pub async fn add_order_line_with_modifiers(
    pool: &PgPool,
    cashier: &Cashier,
    key: IdempotencyKey,
    correlation_id: &str,
    order_id: Uuid,
    product_id: Uuid,
    quantity: u32,
    modifiers: &[Uuid],
) -> Result<Completed, CommandError> {
    add_order_line_with_choices(
        pool,
        cashier,
        key,
        correlation_id,
        order_id,
        product_id,
        quantity,
        modifiers,
        &[],
    )
    .await
}

/// `add_order_line` (V5): permission `sale.create`, by any cashier at the
/// order's till. The line takes the product's name and price as they are now
/// and keeps them; a later price change never reaches it. It carries
/// `modifiers` (at most 10, each once: `too_many_modifiers`,
/// `modifier_repeated`, before the transaction), each with its name and
/// price change as the list has them now, and `options`, one for each question
/// the dish asks (V33: `too_many_answers`, `answer_repeated`, before the
/// transaction), as the menu has them now. `quantity` is 1 to 9999
/// (`quantity_invalid`, before the transaction). Refusals stored:
/// `product_not_enabled`, `order_not_found`, `order_not_open`,
/// `too_many_lines` (200 at once), `product_not_found`, `product_inactive`,
/// `currency_mismatch`, `dish_off_today` (in the order's branch),
/// `modifier_not_found` (also a retired one), `option_not_found` (retired, or
/// not one the dish offers), `answer_repeated` (two for one question),
/// `choice_required` (a question unanswered), `unit_price_too_high` (a unit
/// with its modifiers and answers over K1,000,000).
/// Audited.
#[allow(clippy::too_many_arguments)]
pub async fn add_order_line_with_choices(
    pool: &PgPool,
    cashier: &Cashier,
    key: IdempotencyKey,
    correlation_id: &str,
    order_id: Uuid,
    product_id: Uuid,
    quantity: u32,
    modifiers: &[Uuid],
    options: &[Uuid],
) -> Result<Completed, CommandError> {
    check_quantity(quantity).map_err(refused)?;
    check_modifier_ids(modifiers).map_err(|e| CommandError::Refused(e.code()))?;
    check_option_ids(options).map_err(|e| CommandError::Refused(e.code()))?;
    // Without modifiers or answers, the fingerprint is the one a plain line
    // always had; without answers, the one a line with modifiers had.
    let mut canonical = format!("{order_id}|{product_id}|{quantity}");
    if !modifiers.is_empty() || !options.is_empty() {
        canonical.push('|');
        canonical.push_str(&ids_canonical(modifiers));
    }
    if !options.is_empty() {
        canonical.push('|');
        canonical.push_str(&ids_canonical(options));
    }
    let modifiers = modifiers.to_vec();
    let options = options.to_vec();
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
            let modifiers = modifiers.clone();
            let options = options.clone();
            Box::pin(async move {
                if let Some(refusal) = require_product(tx, Product::Restaurant).await? {
                    return Ok(refusal);
                }
                let locked = match lock_open_order(tx, till, order_id).await? {
                    Ok(locked) => locked,
                    Err(code) => return refuse(code),
                };
                let next = next_record(tx, order_id).await?;
                if let Err(refusal) = next.check_room() {
                    return refuse(refusal.code());
                }
                let line = match price_line(
                    tx,
                    locked.branch,
                    &locked.session_currency,
                    product_id,
                    quantity as i32,
                    &modifiers,
                    &options,
                )
                .await?
                {
                    Ok(line) => line,
                    Err(code) => return refuse(code),
                };
                record_line(
                    tx,
                    order_id,
                    next.seq,
                    next.line_no,
                    "add",
                    &line,
                    Some(quantity as i32),
                    None,
                    Recorder::Staff(actor),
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
/// the order's till. A new record for the line, at the price it was added at
/// and with its modifiers as they were.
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
    set_order_line_quantity_with_reason(
        pool,
        cashier,
        key,
        correlation_id,
        order_id,
        line_no,
        quantity,
        None,
    )
    .await
}

/// [`set_order_line_quantity`] with a reason, which a cut of a line the
/// kitchen has needs: lowering it below what was last sent needs someone at
/// the till holding `till.manage` (`not_permitted`), then a reason
/// (`reason_required`), both stored; a reason is checked before the
/// transaction (`reason_too_long`, `reason_invalid`, or `reason_required`
/// for a blank one).
#[allow(clippy::too_many_arguments)]
pub async fn set_order_line_quantity_with_reason(
    pool: &PgPool,
    cashier: &Cashier,
    key: IdempotencyKey,
    correlation_id: &str,
    order_id: Uuid,
    line_no: i16,
    quantity: u32,
    reason: Option<&str>,
) -> Result<Completed, CommandError> {
    check_quantity(quantity).map_err(refused)?;
    let reason = reason.map(cancel_reason).transpose().map_err(refused)?;
    let canonical = match &reason {
        None => format!("{order_id}|{line_no}|{quantity}"),
        Some(reason) => format!("{order_id}|{line_no}|{quantity}|{reason}"),
    };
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
            let reason = reason.clone();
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
                if let Err(code) = cut_allowed(
                    tx,
                    order_id,
                    line_no,
                    quantity as i32,
                    actor.user,
                    reason.is_some(),
                )
                .await?
                {
                    return refuse(code);
                }
                let next = next_record(tx, order_id).await?;
                record_line(
                    tx,
                    order_id,
                    next.seq,
                    line_no,
                    "set_quantity",
                    &line,
                    Some(quantity as i32),
                    reason.as_deref(),
                    Recorder::Staff(actor),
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

/// Whether the caller holds `till.manage` (Owner, Manager).
async fn may_manage(tx: &mut CommandTx<Retail>, user: Uuid) -> Result<bool, sqlx::Error> {
    tx.fetch_scalar(
        sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM organization.member_permissions_v1 \
             WHERE user_id = $1 AND permission_code = 'till.manage' \
               AND membership_status = 'active')",
        )
        .bind(user),
    )
    .await
}

/// A line going to `new` units (0 for a removal) against what the kitchen
/// last had of it: a cut needs `till.manage`, then a reason.
async fn cut_allowed(
    tx: &mut CommandTx<Retail>,
    order: Uuid,
    line_no: i16,
    new: i32,
    user: Uuid,
    has_reason: bool,
) -> Result<Result<(), &'static str>, sqlx::Error> {
    let sent: Option<(Option<i32>,)> = tx
        .fetch_optional(
            sqlx::query_as(
                "SELECT quantity FROM retail.restaurant_kitchen_ticket_lines \
                 WHERE order_id = $1 AND line_no = $2 ORDER BY seq DESC LIMIT 1",
            )
            .bind(order)
            .bind(line_no),
        )
        .await?;
    let sent = sent.and_then(|(quantity,)| quantity).unwrap_or(0);
    if new >= sent {
        return Ok(Ok(()));
    }
    let manages = may_manage(tx, user).await?;
    Ok(check_cut(sent, new, manages, has_reason).map_err(|refusal| refusal.code()))
}

/// `set_order_line_modifiers` (V5): permission `sale.create`, by any cashier
/// at the order's till. A new record for the line (action `set_modifiers`),
/// at the product price it was added at and its quantity, carrying
/// `modifiers` instead (none clears them), each as the list has it now; at
/// most 10, each once (`too_many_modifiers`, `modifier_repeated`, before the
/// transaction). Refusals stored: `product_not_enabled`, `order_not_found`,
/// `order_not_open`, `line_not_found`, `modifier_not_found` (also a retired
/// one), `unit_price_too_high`. Audited.
pub async fn set_order_line_modifiers(
    pool: &PgPool,
    cashier: &Cashier,
    key: IdempotencyKey,
    correlation_id: &str,
    order_id: Uuid,
    line_no: i16,
    modifiers: &[Uuid],
) -> Result<Completed, CommandError> {
    check_modifier_ids(modifiers).map_err(|e| CommandError::Refused(e.code()))?;
    let canonical = format!("{order_id}|{line_no}|{}", ids_canonical(modifiers));
    let command = Command::new(
        "set_order_line_modifiers",
        key,
        Fingerprint::new(1, canonical.as_bytes()),
        correlation_id,
    );
    let till = cashier.till_id();
    let actor = Actor::of(cashier);
    let modifiers = modifiers.to_vec();
    CommandTx::run_pos(
        pool,
        cashier,
        CREATE,
        command,
        |tx: &mut CommandTx<Retail>| {
            let modifiers = modifiers.clone();
            Box::pin(async move {
                if let Some(refusal) = require_product(tx, Product::Restaurant).await? {
                    return Ok(refusal);
                }
                if let Err(code) = lock_open_order(tx, till, order_id).await? {
                    return refuse(code);
                }
                let Some(mut line) = line_now(tx, order_id, line_no).await? else {
                    return refuse("line_not_found");
                };
                line.modifiers = match chosen_modifiers(tx, &modifiers).await? {
                    Ok(chosen) => chosen,
                    Err(code) => return refuse(code),
                };
                if let Err(code) = line.check_price() {
                    return refuse(code);
                }
                let next = next_record(tx, order_id).await?;
                let quantity = Some(line.quantity);
                record_line(
                    tx,
                    order_id,
                    next.seq,
                    line_no,
                    "set_modifiers",
                    &line,
                    quantity,
                    None,
                    Recorder::Staff(actor),
                )
                .await?;
                Ok(Decision::Commit {
                    result: shown(tx, order_id).await?,
                    audit: Audit::new("set_order_line_modifiers", "restaurant_order", order_id),
                    events: vec![],
                })
            })
        },
    )
    .await
}

/// `set_order_line_choices` (V33): permission `sale.create`, by any cashier
/// at the order's till. A new record for the line (action `set_choices`), at
/// the product price it was added at, with its quantity and modifiers,
/// answering its dish's questions as the menu has them now; `options` as for
/// [`add_order_line_with_choices`]. Refusals stored: `product_not_enabled`,
/// `order_not_found`, `order_not_open`, `line_not_found`,
/// `option_not_found`, `answer_repeated`, `choice_required`, `unit_price_too_high`. Audited.
pub async fn set_order_line_choices(
    pool: &PgPool,
    cashier: &Cashier,
    key: IdempotencyKey,
    correlation_id: &str,
    order_id: Uuid,
    line_no: i16,
    options: &[Uuid],
) -> Result<Completed, CommandError> {
    check_option_ids(options).map_err(|e| CommandError::Refused(e.code()))?;
    let canonical = format!("{order_id}|{line_no}|{}", ids_canonical(options));
    let command = Command::new(
        "set_order_line_choices",
        key,
        Fingerprint::new(1, canonical.as_bytes()),
        correlation_id,
    );
    let till = cashier.till_id();
    let actor = Actor::of(cashier);
    let options = options.to_vec();
    CommandTx::run_pos(
        pool,
        cashier,
        CREATE,
        command,
        |tx: &mut CommandTx<Retail>| {
            let options = options.clone();
            Box::pin(async move {
                if let Some(refusal) = require_product(tx, Product::Restaurant).await? {
                    return Ok(refusal);
                }
                if let Err(code) = lock_open_order(tx, till, order_id).await? {
                    return refuse(code);
                }
                let Some(mut line) = line_now(tx, order_id, line_no).await? else {
                    return refuse("line_not_found");
                };
                share_menu(tx).await?;
                line.answers = match answer(&offered(tx, line.product_ref).await?, &options) {
                    Ok(answers) => answers,
                    Err(refusal) => return refuse(refusal.code()),
                };
                if let Err(code) = line.check_price() {
                    return refuse(code);
                }
                let next = next_record(tx, order_id).await?;
                let quantity = Some(line.quantity);
                record_line(
                    tx,
                    order_id,
                    next.seq,
                    line_no,
                    "set_choices",
                    &line,
                    quantity,
                    None,
                    Recorder::Staff(actor),
                )
                .await?;
                Ok(Decision::Commit {
                    result: shown(tx, order_id).await?,
                    audit: Audit::new("set_order_line_choices", "restaurant_order", order_id),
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
    remove_order_line_with_reason(pool, cashier, key, correlation_id, order_id, line_no, None).await
}

/// [`remove_order_line`] with a reason, which removing a line the kitchen
/// has needs, as for [`set_order_line_quantity_with_reason`].
pub async fn remove_order_line_with_reason(
    pool: &PgPool,
    cashier: &Cashier,
    key: IdempotencyKey,
    correlation_id: &str,
    order_id: Uuid,
    line_no: i16,
    reason: Option<&str>,
) -> Result<Completed, CommandError> {
    let reason = reason.map(cancel_reason).transpose().map_err(refused)?;
    let canonical = match &reason {
        None => format!("{order_id}|{line_no}"),
        Some(reason) => format!("{order_id}|{line_no}|{reason}"),
    };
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
            let reason = reason.clone();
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
                if let Err(code) =
                    cut_allowed(tx, order_id, line_no, 0, actor.user, reason.is_some()).await?
                {
                    return refuse(code);
                }
                let next = next_record(tx, order_id).await?;
                record_line(
                    tx,
                    order_id,
                    next.seq,
                    line_no,
                    "remove",
                    &line,
                    None,
                    reason.as_deref(),
                    Recorder::Staff(actor),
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
                if !locked.own_till {
                    return refuse("order_not_found");
                }
                // As for closing a till session: its opener, or anyone at
                // the till holding `till.manage` (finding 3, 26 Dec 2026).
                let opener = locked.opener == user;
                let manages = opener || may_manage(tx, user).await?;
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
                tell_kitchen_cancelled(
                    tx,
                    order_id,
                    &reason,
                    user,
                    Some(actor.device),
                    Some(actor.session),
                )
                .await?;
                close_sitting_of(tx, order_id, user, "The table's order was cancelled").await?;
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

/// `cancel_order_as_member` (V5, decided by Mwapsam 27 Dec 2026): permission
/// `till.manage` (Owner, Manager), with a member's own token from the
/// business workspace, so a manager away from the till clears a stuck order
/// and its till session can close. Any branch's open order, with a reason;
/// the kitchen is told as for a cancel at the till. Refusals: `reason_*`
/// (not stored), and stored `product_not_enabled`, `order_not_found` (also
/// another organization's), `order_not_open`. Audited.
pub async fn cancel_order_as_member(
    pool: &PgPool,
    signed_in: &SignedIn,
    key: IdempotencyKey,
    correlation_id: &str,
    order_id: Uuid,
    reason: &str,
) -> Result<Completed, CommandError> {
    let reason = cancel_reason(reason).map_err(refused)?;
    let canonical = format!("{order_id}|{reason}");
    let command = Command::new(
        "cancel_order_as_member",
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
        |tx: &mut CommandTx<Retail>| Box::pin(cancel_anywhere(tx, user, order_id, reason.clone())),
    )
    .await
}

/// `cancel_disconnected_order` (slice 2c; Mwapsam, 2 Jan 2027): permission
/// `till.manage`, at another till with the Owner's or Manager's PIN: cancels
/// an open order of a disconnected till, so its session can close. On their
/// own phone they use [`cancel_order_as_member`], whose refusals these are,
/// with `till_still_connected` while the till has an active device.
pub async fn cancel_disconnected_order(
    pool: &PgPool,
    at_till: &Terminal,
    key: IdempotencyKey,
    correlation_id: &str,
    order_id: Uuid,
    reason: &str,
) -> Result<Completed, CommandError> {
    let reason = cancel_reason(reason).map_err(refused)?;
    let decider = Decider::AtTill(at_till);
    let canonical = format!("{order_id}|{reason}{}", decider.fingerprint());
    let command = Command::new(
        "cancel_disconnected_order",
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
                        "SELECT ts.till_id FROM retail.restaurant_orders o \
                     JOIN retail.till_sessions ts ON ts.id = o.till_session_id WHERE o.id = $1",
                        order_id,
                        "order_not_found",
                    )
                    .await?;
                    match till {
                        Ok(_) => cancel_anywhere(tx, user, order_id, reason).await,
                        Err(code) => refuse(code),
                    }
                })
            },
        )
        .await
}

/// Cancels an open order of any till, for a member holding `till.manage`.
async fn cancel_anywhere(
    tx: &mut CommandTx<Retail>,
    user: Uuid,
    order_id: Uuid,
    reason: String,
) -> Result<Decision, sqlx::Error> {
    if let Some(refusal) = require_product(tx, Product::Restaurant).await? {
        return Ok(refusal);
    }
    let status: Option<(String,)> = tx
        .fetch_optional(
            sqlx::query_as("SELECT status FROM retail.restaurant_orders WHERE id = $1 FOR UPDATE")
                .bind(order_id),
        )
        .await?;
    let Some((status,)) = status else {
        return refuse("order_not_found");
    };
    let status = OrderStatus::parse(&status)
        .map_err(|_| sqlx::Error::Protocol("an order has an unknown status".into()))?;
    if let Err(refusal) = check_open(status) {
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
    tell_kitchen_cancelled(tx, order_id, &reason, user, None, None).await?;
    close_sitting_of(tx, order_id, user, "The table's order was cancelled").await?;
    Ok(Decision::Commit {
        result: shown(tx, order_id).await?,
        audit: Audit::new("cancel_order", "restaurant_order", order_id),
        events: vec![],
    })
}

/// One order this till serves, as it stands, or none (also for another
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
            sqlx::query_as(concat!(order_json!(), " AND ", served_at!("$2")))
                .bind(order_id)
                .bind(cashier.till_id()),
        )
        .await?;
    tx.finish().await?;
    text.map(|(text,)| serde_json::from_str(&text))
        .transpose()
        .map_err(|e| CommandError::Database(sqlx::Error::Decode(Box::new(e))))
}

/// A page of a branch's open or billed orders.
#[derive(Debug)]
pub struct OrderPage {
    pub orders: Vec<Value>,
    pub next_cursor: Option<Uuid>,
}

/// `list_open_orders` (V5, decided by Mwapsam 27 Dec 2026): at a till, the
/// open orders of every till session in that till's branch, oldest first,
/// as summaries (the full order is read by id, at its own till), a page at
/// a time after the order `after`. Billed, paid and cancelled orders are
/// left out. Refused `product_not_enabled` outside Restaurant.
pub async fn list_open_orders(
    pool: &PgPool,
    cashier: &Cashier,
    after: Option<Uuid>,
    limit: u16,
) -> Result<OrderPage, CommandError> {
    let mut tx = ReadTx::<Retail>::begin_pos(pool, cashier, None).await?;
    require_product_for_read(&mut tx, Product::Restaurant).await?;
    let rows: Vec<(Uuid, String)> = tx
        .fetch_all(
            sqlx::query_as(concat!(
                "SELECT o.id, json_build_object( \
                   'order_id', o.id, \
                   'status', o.status, \
                   'call_number', o.call_number, \
                   'table_id', o.table_id, \
                   'table_name', rt.name, \
                   'till_session_id', o.till_session_id, \
                   'till_code', t.code, \
                   'opened_by_user_id', o.created_by_user_id, \
                   'created_at', to_char(o.created_at AT TIME ZONE 'UTC', \
                                         'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'), \
                   'currency', ts.currency::text, \
                   'line_count', s.line_count, \
                   'total_minor', s.total_minor)::text \
                 FROM retail.till_sessions ts \
                 JOIN retail.tills t ON t.id = ts.till_id AND t.organization_id = ts.organization_id \
                 JOIN retail.restaurant_orders o \
                   ON o.organization_id = ts.organization_id AND o.till_session_id = ts.id \
                  AND o.status = 'open' \
                 LEFT JOIN retail.restaurant_tables rt \
                   ON rt.organization_id = o.organization_id AND rt.id = o.table_id \
                 CROSS JOIN LATERAL (SELECT count(*)::int AS line_count, \
                     COALESCE(sum((l.unit_price_minor + mm.changes + cc.changes) * l.quantity), 0)::bigint \
                       AS total_minor \
                   FROM ",
                active_lines!(),
                line_extras!(),
                " WHERE l.action <> 'remove') s \
                 WHERE ts.branch_ref = (SELECT branch_ref FROM retail.tills WHERE id = $1) \
                   AND ($2::uuid IS NULL OR (o.created_at, o.id) > \
                        (SELECT a.created_at, a.id FROM retail.restaurant_orders a \
                          WHERE a.id = $2)) \
                 ORDER BY o.created_at, o.id LIMIT $3"
            ))
            .bind(cashier.till_id())
            .bind(after)
            .bind(i64::from(limit) + 1),
        )
        .await?;
    tx.finish().await?;
    let more = rows.len() > usize::from(limit);
    let mut orders = Vec::with_capacity(rows.len());
    let mut last = None;
    for (id, text) in rows.into_iter().take(usize::from(limit)) {
        orders.push(parse(&text).map_err(CommandError::Database)?);
        last = Some(id);
    }
    Ok(OrderPage {
        orders,
        next_cursor: if more { last } else { None },
    })
}
