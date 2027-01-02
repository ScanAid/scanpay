//! Restaurant kitchen tickets (04 §8.4; V5, decided by Mwapsam 26 Dec 2026;
//! the ticket rules chosen 27 Dec 2026). Any cashier at the order's till
//! sends it: the ticket holds what changed since the last one, numbered per
//! order and fed per branch in the order tickets commit, so a kitchen screen
//! reading after its last feed number misses none. The API records and lists
//! tickets; printing, screens and course timing stay with clients. Billing
//! doesn't depend on tickets, so an order is sent whatever its status, except
//! cancelled. Cancelling an order the kitchen has seen sends one last
//! ticket, marked `cancel` (27 Dec 2026).
//!
//! Lock order (TX-6): the order, then the branch's feed (a transaction lock
//! held to commit).

use scanpay_tx::{
    Audit, Cashier, Command, CommandError, CommandTx, Completed, Decision, Fingerprint, ReadTx,
    domain::Retail,
};
use scanpay_types::{IdempotencyKey, Product};
use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

use super::organization_product::{require_product, require_product_for_read};
use super::restaurant_order::served_at;
use crate::domain::restaurant_kitchen::{
    Change, KitchenRefusal, LineNow, LineSent, cancel_changes, changes,
};

const CREATE: &str = "sale.create";

/// The modifiers on record `$seq` of ticket line `k`'s order, by name.
macro_rules! modifiers_of {
    ($seq:literal) => {
        concat!(
            "(SELECT COALESCE(json_agg(json_build_object( \
                 'modifier_id', m.modifier_ref, 'name', m.modifier_name) ORDER BY m.position), \
                 '[]'::json) \
               FROM retail.restaurant_order_line_modifiers m \
              WHERE m.organization_id = k.organization_id AND m.order_id = k.order_id \
                AND m.seq = ",
            $seq,
            ")"
        )
    };
}

/// The answers on record `$seq` of ticket line `k`'s order (V33).
macro_rules! choices_of {
    ($seq:literal) => {
        concat!(
            "(SELECT COALESCE(json_agg(json_build_object( \
                 'choice_id', c.choice_ref, 'name', c.choice_name, \
                 'option_id', c.option_ref, 'option_name', c.option_name) ORDER BY c.position), \
                 '[]'::json) \
               FROM retail.restaurant_order_line_choices c \
              WHERE c.organization_id = k.organization_id AND c.order_id = k.order_id \
                AND c.seq = ",
            $seq,
            ")"
        )
    };
}

/// One ticket `t` (with its order `o` and table `tb`) as the API shows it.
macro_rules! ticket_object {
    () => {
        concat!(
            "json_build_object( \
               'ticket_id', t.id, \
               'order_id', t.order_id, \
               'ticket_no', t.ticket_no, \
               'kind', t.kind, \
               'cancel_reason', t.cancel_reason, \
               'feed_no', t.feed_no, \
               'call_number', o.call_number, \
               'table_id', o.table_id, \
               'table_name', tb.name, \
               'sent_at', to_char(t.sent_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'), \
               'lines', (SELECT json_agg(json_build_object( \
                   'line_no', k.line_no, \
                   'change', k.change, \
                   'station', COALESCE(k.station, 'kitchen'), \
                   'product_name', r.product_name, \
                   'quantity', k.quantity, \
                   'previous_quantity', k.previous_quantity, \
                   'modifiers', ",
            modifiers_of!("k.seq"),
            ", \
                   'previous_modifiers', CASE WHEN prev.seq IS NULL THEN NULL ELSE ",
            modifiers_of!("prev.seq"),
            " END, \
                   'choices', ",
            choices_of!("k.seq"),
            ", \
                   'previous_choices', CASE WHEN prev.seq IS NULL THEN NULL ELSE ",
            choices_of!("prev.seq"),
            " END, \
                   'note', (SELECT gl.note FROM retail.restaurant_order_lines a \
                              JOIN retail.restaurant_guest_order_lines gl \
                                ON gl.organization_id = a.organization_id \
                               AND gl.guest_order_id = a.guest_order_id \
                               AND gl.line_no = a.guest_line_no \
                             WHERE a.organization_id = k.organization_id \
                               AND a.order_id = k.order_id AND a.line_no = k.line_no \
                               AND a.guest_order_id IS NOT NULL), \
                   'reason', r.reason) ORDER BY k.line_no) \
                 FROM retail.restaurant_kitchen_ticket_lines k \
                 JOIN retail.restaurant_order_lines r \
                   ON r.organization_id = k.organization_id AND r.order_id = k.order_id \
                  AND r.seq = k.seq \
                 LEFT JOIN LATERAL (SELECT p.seq FROM retail.restaurant_kitchen_ticket_lines p \
                     WHERE p.organization_id = k.organization_id AND p.order_id = k.order_id \
                       AND p.line_no = k.line_no AND p.ticket_id <> k.ticket_id \
                       AND p.seq <= k.seq \
                     ORDER BY p.seq DESC LIMIT 1) prev ON true \
                WHERE k.organization_id = t.organization_id AND k.ticket_id = t.id))"
        )
    };
}

/// Tickets `t` with their orders and tables.
macro_rules! tickets_from {
    () => {
        " FROM retail.restaurant_kitchen_tickets t \
          JOIN retail.restaurant_orders o \
            ON o.organization_id = t.organization_id AND o.id = t.order_id \
          LEFT JOIN retail.restaurant_tables tb \
            ON tb.organization_id = o.organization_id AND tb.id = o.table_id "
    };
}

fn parse(text: &str) -> Result<Value, sqlx::Error> {
    serde_json::from_str(text).map_err(|e| sqlx::Error::Decode(Box::new(e)))
}

fn decode(text: &str) -> Result<Value, CommandError> {
    parse(text).map_err(CommandError::Database)
}

/// A line's latest record, or its latest ticket line: number, record,
/// quantity and its modifiers and answers as one set.
type LineRow = (i16, i32, Option<i32>, Vec<Uuid>);

/// `send_order` (V5): permission `sale.create`, by any cashier at the
/// order's till. Records a ticket of what changed since the last one: lines
/// never sent (`new`), sent lines whose quantity, modifiers or answers
/// differ (`changed`), and sent lines since removed (`removed`). Refusals stored:
/// `product_not_enabled`, `order_not_found` (also another till's or another
/// organization's), `order_cancelled`, `nothing_to_send`. Audited.
pub async fn send_order(
    pool: &PgPool,
    cashier: &Cashier,
    key: IdempotencyKey,
    correlation_id: &str,
    order_id: Uuid,
) -> Result<Completed, CommandError> {
    let canonical = order_id.to_string();
    let command = Command::new(
        "send_order",
        key,
        Fingerprint::new(1, canonical.as_bytes()),
        correlation_id,
    );
    let till = cashier.till_id();
    let user = cashier.user_id();
    let device = cashier.device_id();
    let cashier_session = cashier.cashier_session_id();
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
                let organization = tx.organization_id().as_uuid();
                let order: Option<(String, Uuid, Uuid)> = tx
                    .fetch_optional(
                        sqlx::query_as(concat!(
                            "SELECT o.status, ts.id, ts.branch_ref \
                             FROM retail.restaurant_orders o \
                             JOIN retail.till_sessions ts \
                               ON ts.id = o.till_session_id \
                              AND ts.organization_id = o.organization_id \
                             WHERE o.id = $1 AND ",
                            served_at!("$2"),
                            " FOR UPDATE OF o"
                        ))
                        .bind(order_id)
                        .bind(till),
                    )
                    .await?;
                let Some((status, session, branch)) = order else {
                    return Ok(Decision::Refuse {
                        code: "order_not_found",
                    });
                };
                if status == "cancelled" {
                    return Ok(Decision::Refuse {
                        code: KitchenRefusal::OrderCancelled.code(),
                    });
                }
                let (now, sent) = lines_of(tx, organization, order_id).await?;
                let lines = changes(&now, &sent);
                if lines.is_empty() {
                    return Ok(Decision::Refuse {
                        code: KitchenRefusal::NothingToSend.code(),
                    });
                }
                let ticket = write_ticket(
                    tx,
                    &Ticket {
                        organization,
                        order_id,
                        session,
                        branch,
                        sender: Sender::Staff {
                            user,
                            device: Some(device),
                            cashier_session: Some(cashier_session),
                        },
                        cancel_reason: None,
                    },
                    &lines,
                )
                .await?;
                let text: String = tx
                    .fetch_scalar(
                        sqlx::query_scalar(concat!(
                            "SELECT ",
                            ticket_object!(),
                            "::text",
                            tickets_from!(),
                            "WHERE t.id = $1"
                        ))
                        .bind(ticket),
                    )
                    .await?;
                Ok(Decision::Commit {
                    result: parse(&text)?,
                    audit: Audit::new("send_order", "restaurant_order", order_id),
                    events: vec![],
                })
            })
        },
    )
    .await
}

/// Each line of the order as it stands and as the kitchen last had it.
async fn lines_of(
    tx: &mut CommandTx<Retail>,
    organization: Uuid,
    order_id: Uuid,
) -> Result<(Vec<LineNow>, Vec<LineSent>), sqlx::Error> {
    let now: Vec<LineRow> = tx
        .fetch_all(
            sqlx::query_as(
                "SELECT l.line_no, l.seq, l.quantity, \
                        retail.restaurant_order_record_modifiers($1, $2, l.seq) \
                        || retail.restaurant_order_record_choices($1, $2, l.seq) \
                 FROM (SELECT DISTINCT ON (line_no) line_no, seq, quantity \
                         FROM retail.restaurant_order_lines \
                        WHERE order_id = $2 ORDER BY line_no, seq DESC) l",
            )
            .bind(organization)
            .bind(order_id),
        )
        .await?;
    let sent: Vec<LineRow> = tx
        .fetch_all(
            sqlx::query_as(
                "SELECT k.line_no, k.seq, k.quantity, \
                        retail.restaurant_order_record_modifiers($1, $2, k.seq) \
                        || retail.restaurant_order_record_choices($1, $2, k.seq) \
                 FROM (SELECT DISTINCT ON (line_no) line_no, seq, quantity \
                         FROM retail.restaurant_kitchen_ticket_lines \
                        WHERE order_id = $2 ORDER BY line_no, seq DESC) k",
            )
            .bind(organization)
            .bind(order_id),
        )
        .await?;
    let now = now
        .into_iter()
        .map(|(line_no, seq, quantity, modifiers)| LineNow {
            line_no,
            seq,
            quantity,
            modifiers,
        })
        .collect();
    let sent = sent
        .into_iter()
        .map(|(line_no, seq, quantity, modifiers)| LineSent {
            line_no,
            seq,
            quantity,
            modifiers,
        })
        .collect();
    Ok((now, sent))
}

/// Who a ticket is from: staff, with their device and cashier session at a
/// till, or a guest's order (V32, M3).
enum Sender {
    Staff {
        user: Uuid,
        device: Option<Uuid>,
        cashier_session: Option<Uuid>,
    },
    Guest {
        order: Uuid,
    },
}

/// Who sends a ticket, for which order, and (for a cancel) why.
struct Ticket {
    organization: Uuid,
    order_id: Uuid,
    session: Uuid,
    branch: Uuid,
    sender: Sender,
    /// `Some` makes it the order's cancel ticket.
    cancel_reason: Option<String>,
}

/// Writes a ticket of `lines`, next in its order and its branch's feed, and
/// returns its id.
async fn write_ticket(
    tx: &mut CommandTx<Retail>,
    ticket: &Ticket,
    lines: &[Change],
) -> Result<Uuid, sqlx::Error> {
    // The branch's feed numbers commit in order: one sender at a time per
    // branch, to commit.
    tx.execute(
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))").bind(format!(
            "restaurant_kitchen_feed:{}:{}",
            ticket.organization, ticket.branch
        )),
    )
    .await?;
    let (ticket_no, feed_no): (i32, i64) = tx
        .fetch_optional(
            sqlx::query_as(
                "SELECT (SELECT COALESCE(max(ticket_no), 0) + 1 \
                           FROM retail.restaurant_kitchen_tickets \
                          WHERE order_id = $1)::int, \
                        (SELECT COALESCE(max(feed_no), 0) + 1 \
                           FROM retail.restaurant_kitchen_tickets \
                          WHERE branch_ref = $2)::bigint",
            )
            .bind(ticket.order_id)
            .bind(ticket.branch),
        )
        .await?
        .ok_or(sqlx::Error::RowNotFound)?;
    let id = Uuid::now_v7();
    let (user, device, cashier_session, guest_order) = match ticket.sender {
        Sender::Staff {
            user,
            device,
            cashier_session,
        } => (Some(user), device, cashier_session, None),
        Sender::Guest { order } => (None, None, None, Some(order)),
    };
    let kind = if ticket.cancel_reason.is_some() {
        "cancel"
    } else {
        "send"
    };
    tx.execute(
        sqlx::query(
            "INSERT INTO retail.restaurant_kitchen_tickets \
               (organization_id, id, order_id, ticket_no, branch_ref, feed_no, \
                till_session_ref, sent_by_user_id, device_ref, cashier_session_ref, \
                sent_at, kind, cancel_reason, guest_order_id) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, clock_timestamp(), $11, $12, $13)",
        )
        .bind(ticket.organization)
        .bind(id)
        .bind(ticket.order_id)
        .bind(ticket_no)
        .bind(ticket.branch)
        .bind(feed_no)
        .bind(ticket.session)
        .bind(user)
        .bind(device)
        .bind(cashier_session)
        .bind(kind)
        .bind(ticket.cancel_reason.as_deref())
        .bind(guest_order),
    )
    .await?;
    let line_nos: Vec<i16> = lines.iter().map(|c| c.line_no).collect();
    let kinds: Vec<&str> = lines.iter().map(|c| c.kind.as_str()).collect();
    let seqs: Vec<i32> = lines.iter().map(|c| c.seq).collect();
    let quantities: Vec<Option<i32>> = lines.iter().map(|c| c.quantity).collect();
    let previous: Vec<Option<i32>> = lines.iter().map(|c| c.previous_quantity).collect();
    tx.execute(
        sqlx::query(
            "INSERT INTO retail.restaurant_kitchen_ticket_lines \
               (organization_id, ticket_id, order_id, line_no, change, seq, \
                quantity, previous_quantity) \
             SELECT $1, $2, $3, x.line_no, x.change, x.seq, x.quantity, x.previous \
             FROM unnest($4::smallint[], $5::text[], $6::int[], $7::int[], \
                         $8::int[]) AS x(line_no, change, seq, quantity, previous)",
        )
        .bind(ticket.organization)
        .bind(id)
        .bind(ticket.order_id)
        .bind(&line_nos)
        .bind(&kinds)
        .bind(&seqs)
        .bind(&quantities)
        .bind(&previous),
    )
    .await?;
    Ok(id)
}

/// Sends the kitchen what a guest's accepted order just put on the table's
/// order (V32, M3), with anything staff had added and not sent.
pub(super) async fn send_guest_order(
    tx: &mut CommandTx<Retail>,
    order_id: Uuid,
    session: Uuid,
    branch: Uuid,
    guest_order: Uuid,
) -> Result<(), sqlx::Error> {
    let organization = tx.organization_id().as_uuid();
    let (now, sent) = lines_of(tx, organization, order_id).await?;
    write_ticket(
        tx,
        &Ticket {
            organization,
            order_id,
            session,
            branch,
            sender: Sender::Guest { order: guest_order },
            cancel_reason: None,
        },
        &changes(&now, &sent),
    )
    .await?;
    Ok(())
}

/// Tells the kitchen an order was just cancelled (V5, decided by Mwapsam 27
/// Dec 2026): in the cancel's own transaction, one last ticket marked
/// `cancel` with `reason`, removing every line the kitchen has against what
/// it had. Nothing for an order the kitchen never saw or no longer has
/// anything of. `device` and `cashier_session` are `None` for a member
/// cancelling from the workspace.
pub(super) async fn tell_kitchen_cancelled(
    tx: &mut CommandTx<Retail>,
    order_id: Uuid,
    reason: &str,
    user: Uuid,
    device: Option<Uuid>,
    cashier_session: Option<Uuid>,
) -> Result<(), sqlx::Error> {
    let organization = tx.organization_id().as_uuid();
    let (session, branch): (Uuid, Uuid) = tx
        .fetch_optional(
            sqlx::query_as(
                "SELECT s.id, s.branch_ref \
                 FROM retail.restaurant_orders o \
                 JOIN retail.till_sessions s \
                   ON s.id = o.till_session_id AND s.organization_id = o.organization_id \
                 WHERE o.id = $1",
            )
            .bind(order_id),
        )
        .await?
        .ok_or(sqlx::Error::RowNotFound)?;
    let (now, sent) = lines_of(tx, organization, order_id).await?;
    let lines = cancel_changes(&now, &sent);
    if lines.is_empty() {
        return Ok(());
    }
    write_ticket(
        tx,
        &Ticket {
            organization,
            order_id,
            session,
            branch,
            sender: Sender::Staff {
                user,
                device,
                cashier_session,
            },
            cancel_reason: Some(reason.to_owned()),
        },
        &lines,
    )
    .await?;
    Ok(())
}

/// One order's tickets, by number, at the order's till; none for another
/// till's or another organization's order. `product_not_enabled` outside
/// Restaurant.
pub async fn list_order_tickets(
    pool: &PgPool,
    cashier: &Cashier,
    order_id: Uuid,
) -> Result<Option<Value>, CommandError> {
    let mut tx = ReadTx::<Retail>::begin_pos(pool, cashier, None).await?;
    require_product_for_read(&mut tx, Product::Restaurant).await?;
    let text: Option<(String,)> = tx
        .fetch_optional(
            sqlx::query_as(concat!(
                "SELECT json_build_object('tickets', COALESCE((SELECT json_agg(",
                ticket_object!(),
                " ORDER BY t.ticket_no)",
                tickets_from!(),
                "WHERE t.order_id = $1), '[]'::json))::text \
                 FROM retail.restaurant_orders o \
                 JOIN retail.till_sessions ts \
                   ON ts.id = o.till_session_id AND ts.organization_id = o.organization_id \
                 WHERE o.id = $1 AND ",
                served_at!("$2")
            ))
            .bind(order_id)
            .bind(cashier.till_id()),
        )
        .await?;
    tx.finish().await?;
    text.map(|(text,)| decode(&text)).transpose()
}

/// The tickets of the cashier's till's branch sent after feed number
/// `after`, in feed order, at most `limit`: a kitchen screen passes the last
/// feed number it has. `product_not_enabled` outside Restaurant.
pub async fn kitchen_feed(
    pool: &PgPool,
    cashier: &Cashier,
    after: i64,
    limit: u32,
) -> Result<Value, CommandError> {
    let mut tx = ReadTx::<Retail>::begin_pos(pool, cashier, None).await?;
    require_product_for_read(&mut tx, Product::Restaurant).await?;
    let (text,): (String,) = tx
        .fetch_optional(
            sqlx::query_as(concat!(
                "SELECT json_build_object('tickets', COALESCE(json_agg(x.ticket ORDER BY x.feed_no), \
                                                      '[]'::json))::text \
                 FROM (SELECT ",
                ticket_object!(),
                " AS ticket, t.feed_no",
                tickets_from!(),
                "WHERE t.branch_ref = (SELECT branch_ref FROM retail.tills WHERE id = $1) \
                   AND t.feed_no > $2 \
                 ORDER BY t.feed_no LIMIT $3) x"
            ))
            .bind(cashier.till_id())
            .bind(after)
            .bind(i64::from(limit)),
        )
        .await?
        .ok_or(CommandError::Database(sqlx::Error::RowNotFound))?;
    tx.finish().await?;
    decode(&text)
}
