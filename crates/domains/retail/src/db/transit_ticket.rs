//! Transit ticket sales (04 §8.4; V2, decided by Mwapsam 27 Dec 2026). A
//! cashier creates an open ticket sale for one scheduled trip with 1 to 20
//! tickets, each a forward stop pair priced from the fare in force; the sale
//! holds those seats at once. Only the till session's opener takes its
//! tenders, by a sale's rules (one cash tender for the whole sale, or
//! recorded and split tenders when `POS_RECORDED_TENDERS` is on); the tender
//! that covers it pays it, issues its receipt number from the till's series
//! and makes its tickets valid, while the trip is still scheduled. Before any
//! tender the cashier who created it, or anyone at the till holding
//! `till.manage`, voids it with a reason, freeing its seats. A valid ticket
//! is validated once, at any till of the organization, while its trip is
//! scheduled; after departure an unvalidated ticket shows `expired`. Every
//! command and read first checks the organization runs Transit (POS-26).
//!
//! A ticket sale's cash enters the till session as one `ticket_in` movement
//! a cash tender: what the till keeps (received less change).
//!
//! Lock order (TX-6): the till session, then the trip, then the sale, then
//! the till (for the receipt number).

use scanpay_tx::{
    Audit, Cashier, Command, CommandError, CommandTx, Completed, Decision, Event, Fingerprint,
    ReadTx, domain::Retail,
};
use scanpay_types::{Currency, IdempotencyKey, Money, Product, new_id};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use super::SaleReader;
use super::decider::{Decider, disconnected_till};
use super::organization_product::{require_product, require_product_for_read};
use super::receipt_shop::issue_receipt_number;
use super::sale::{canonical_tender, currency};
use crate::domain::sale::{TenderIntent, TenderKind};
use crate::domain::tax::{self, TaxRate};
use crate::domain::transit::{Leg, SeatNo, TicketRequest};
use crate::domain::transit_ticket::{
    TicketSaleBalance, TicketSaleStatus, TicketStatus, check_may_validate, check_may_void,
    check_seats, check_ticket_count, check_ticket_sale_id, settle_ticket_tender, void_reason,
};

const CREATE: &str = "sale.create";

/// The UTC instant format every Transit read uses.
macro_rules! utc {
    ($column:literal) => {
        concat!(
            "to_char(",
            $column,
            " AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"')"
        )
    };
}

/// One ticket `k` of trip `t` on route `r` as the API shows it (an
/// expression). A valid ticket of a trip no longer scheduled is `expired`.
macro_rules! ticket_object {
    () => {
        concat!(
            "json_build_object( \
               'ticket_id', k.id, \
               'sale_id', k.sale_id, \
               'ticket_no', k.ticket_no, \
               'trip_id', k.trip_id, \
               'route_id', t.route_id, \
               'route_name', r.name, \
               'departs_at', ",
            utc!("t.departs_at"),
            ", \
               'origin', k.origin, \
               'origin_name', (SELECT s.name FROM retail.transit_route_stops s \
                               WHERE s.organization_id = k.organization_id \
                                 AND s.route_id = t.route_id AND s.position = k.origin), \
               'destination', k.destination, \
               'destination_name', (SELECT s.name FROM retail.transit_route_stops s \
                                    WHERE s.organization_id = k.organization_id \
                                      AND s.route_id = t.route_id \
                                      AND s.position = k.destination), \
               'fare_id', k.fare_id, \
               'currency', k.currency::text, \
               'amount_minor', k.amount_minor, \
               'seat_no', k.seat_no, \
               'status', CASE WHEN k.status = 'valid' AND t.status <> 'scheduled' \
                              THEN 'expired' ELSE k.status END, \
               'validated_at', ",
            utc!("k.validated_at"),
            " \
             )"
        )
    };
}

macro_rules! ticket_from {
    () => {
        " FROM retail.transit_tickets k \
         JOIN retail.transit_trips t \
           ON t.organization_id = k.organization_id AND t.id = k.trip_id \
         JOIN retail.transit_routes r \
           ON r.organization_id = t.organization_id AND r.id = t.route_id"
    };
}

/// One ticket sale as the API shows it; `$1` is the sale id.
macro_rules! sale_json {
    () => {
        concat!(
            "SELECT json_build_object( \
               'sale_id', x.id, \
               'trip_id', x.trip_id, \
               'till_id', x.till_id, \
               'till_session_id', x.till_session_id, \
               'status', x.status, \
               'currency', x.currency::text, \
               'total_minor', x.total_minor, \
               'paid_minor', p.paid, \
               'remaining_minor', CASE WHEN x.status = 'open' THEN x.total_minor - p.paid \
                                       ELSE 0 END, \
               'tax', CASE WHEN x.tax_rate_bp IS NULL THEN NULL ELSE json_build_object( \
                        'rate_percent', to_char(x.tax_rate_bp / 100.0, 'FM990.00'), \
                        'tax_minor', x.tax_minor, \
                        'net_minor', x.total_minor - x.tax_minor) END, \
               'receipt_number', x.receipt_number, \
               'tickets', (SELECT json_agg(",
            ticket_object!(),
            " ORDER BY k.ticket_no)",
            ticket_from!(),
            " WHERE k.organization_id = x.organization_id AND k.sale_id = x.id), \
               'tenders', COALESCE((SELECT json_agg(json_build_object( \
                           'tender_id', d.id, \
                           'origin', d.origin, \
                           'amount_minor', d.amount_minor, \
                           'cash_received_minor', d.cash_received_minor, \
                           'change_minor', d.change_minor, \
                           'method', d.method, \
                           'reference', d.reference, \
                           'recorded_at', ",
            utc!("d.recorded_at"),
            ") ORDER BY d.recorded_at, d.id) \
                         FROM retail.transit_ticket_tenders d \
                         WHERE d.organization_id = x.organization_id AND d.sale_id = x.id), \
                         '[]'::json), \
               'created_by_user_id', x.created_by_user_id, \
               'void_reason', x.void_reason, \
               'version', x.version, \
               'created_at', ",
            utc!("x.created_at"),
            ", \
               'completed_at', ",
            utc!("x.completed_at"),
            " \
             )::text \
             FROM retail.transit_ticket_sales x \
             CROSS JOIN LATERAL (SELECT COALESCE(sum(amount_minor), 0)::bigint AS paid \
                                 FROM retail.transit_ticket_tenders \
                                 WHERE organization_id = x.organization_id AND sale_id = x.id) p \
             WHERE x.id = $1"
        )
    };
}

/// The ticket sale query, for its receipt (`$1` the sale id).
pub(super) const fn sale_json_text() -> &'static str {
    sale_json!()
}

fn parse(text: &str) -> Result<Value, sqlx::Error> {
    serde_json::from_str(text).map_err(|e| sqlx::Error::Decode(Box::new(e)))
}

fn refuse(code: &'static str) -> Result<Decision, sqlx::Error> {
    Ok(Decision::Refuse { code })
}

pub(super) async fn shown(tx: &mut CommandTx<Retail>, sale: Uuid) -> Result<Value, sqlx::Error> {
    let text: String = tx
        .fetch_scalar(sqlx::query_scalar(sale_json!()).bind(sale))
        .await?;
    parse(&text)
}

async fn holds_till_manage(tx: &mut CommandTx<Retail>, user: Uuid) -> Result<bool, sqlx::Error> {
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

/// A trip that is not scheduled, as its refusal.
pub(super) fn not_scheduled(status: &str) -> Option<&'static str> {
    match status {
        "departed" => Some("trip_departed"),
        "cancelled" => Some("trip_cancelled"),
        _ => None,
    }
}

/// `create_ticket_sale` (V2): permission `sale.create`, at a till with an
/// open session. The sale id is the device's UUID v7 and is its idempotency
/// key (`ticket_sale_id_invalid` otherwise). 1 to 20 tickets for one trip,
/// each a forward stop pair (checked by the caller), priced from the fare in
/// force now, in the session's currency; the tax rate in force is kept
/// (V23). The sale holds its seats at once. Refusals stored:
/// `product_not_enabled`, `ticket_count_invalid`, `session_closed`,
/// `trip_not_found`, `trip_departed`, `trip_cancelled`, `stop_not_on_route`,
/// `fare_not_set`, `currency_mismatch`, `trip_full`.
pub async fn create_ticket_sale(
    pool: &PgPool,
    cashier: &Cashier,
    correlation_id: &str,
    sale_id: Uuid,
    trip_id: Uuid,
    tickets: Vec<TicketRequest>,
) -> Result<Completed, CommandError> {
    let key: IdempotencyKey = sale_id
        .to_string()
        .parse()
        .map_err(|_| CommandError::Refused("ticket_sale_id_invalid"))?;
    // A ticket without a seat keeps the fingerprint it had before seats
    // could be numbered.
    let canonical = tickets
        .iter()
        .fold(format!("{sale_id}|{trip_id}"), |text, ticket| {
            let leg = ticket.leg();
            match ticket.seat() {
                None => format!("{text}|{}-{}", leg.origin(), leg.destination()),
                Some(seat) => format!(
                    "{text}|{}-{}@{}",
                    leg.origin(),
                    leg.destination(),
                    seat.number()
                ),
            }
        });
    let command = Command::new(
        "create_ticket_sale",
        key,
        Fingerprint::new(1, canonical.as_bytes()),
        correlation_id,
    );
    let (till, user, device, session_ref) = (
        cashier.till_id(),
        cashier.user_id(),
        cashier.device_id(),
        cashier.cashier_session_id(),
    );
    CommandTx::run_pos(
        pool,
        cashier,
        CREATE,
        command,
        |tx: &mut CommandTx<Retail>| {
            let tickets = tickets.clone();
            let legs: Vec<Leg> = tickets.iter().map(|t| t.leg()).collect();
            Box::pin(async move {
                if let Some(refusal) = require_product(tx, Product::Transit).await? {
                    return Ok(refusal);
                }
                let now_ms: i64 = tx
                    .fetch_scalar(sqlx::query_scalar(
                        "SELECT (extract(epoch FROM clock_timestamp()) * 1000)::bigint",
                    ))
                    .await?;
                if let Err(refusal) = check_ticket_sale_id(sale_id, now_ms) {
                    return refuse(refusal.code());
                }
                if let Err(refusal) = check_ticket_count(legs.len()) {
                    return refuse(refusal.code());
                }
                let session: Option<(Uuid, String, String)> = tx
                    .fetch_optional(
                        sqlx::query_as(
                            "SELECT id, state, currency::text FROM retail.till_sessions \
                             WHERE till_id = $1 AND state IN ('open', 'counting') FOR SHARE",
                        )
                        .bind(till),
                    )
                    .await?;
                let Some((session_id, state, session_currency)) = session else {
                    return refuse("session_closed");
                };
                if state != "open" {
                    return refuse("session_closed");
                }
                let trip: Option<(String, Uuid, i16, i16, bool)> = tx
                    .fetch_optional(
                        sqlx::query_as(
                            "SELECT t.status, t.route_id, t.seats, r.stop_count, \
                                    t.numbered_seats \
                             FROM retail.transit_trips t \
                             JOIN retail.transit_routes r \
                               ON r.organization_id = t.organization_id AND r.id = t.route_id \
                             WHERE t.id = $1 FOR UPDATE OF t",
                        )
                        .bind(trip_id),
                    )
                    .await?;
                let Some((trip_status, route_id, seats, stop_count, numbered)) = trip else {
                    return refuse("trip_not_found");
                };
                if let Some(code) = not_scheduled(&trip_status) {
                    return refuse(code);
                }
                if legs.iter().any(|leg| leg.destination() > stop_count) {
                    return refuse("stop_not_on_route");
                }
                if let Err(refusal) = check_seats(numbered, seats, &tickets) {
                    return refuse(refusal.code());
                }
                let currency = currency(&session_currency)?;
                let mut fares: Vec<(Uuid, i64)> = Vec::with_capacity(legs.len());
                for leg in &legs {
                    let fare: Option<(Uuid, i64, String)> = tx
                        .fetch_optional(
                            sqlx::query_as(
                                "SELECT id, amount_minor, currency::text \
                                 FROM retail.transit_fares \
                                 WHERE route_id = $1 AND origin = $2 AND destination = $3 \
                                   AND cancelled_at IS NULL \
                                   AND effective_from <= clock_timestamp() \
                                 ORDER BY effective_from DESC, created_at DESC, id DESC \
                                 LIMIT 1",
                            )
                            .bind(route_id)
                            .bind(leg.origin())
                            .bind(leg.destination()),
                        )
                        .await?;
                    let Some((fare_id, amount, fare_currency)) = fare else {
                        return refuse("fare_not_set");
                    };
                    if fare_currency != currency.as_str() {
                        return refuse("currency_mismatch");
                    }
                    fares.push((fare_id, amount));
                }
                let live: i64 = tx
                    .fetch_scalar(
                        sqlx::query_scalar(
                            "SELECT count(*) FROM retail.transit_tickets \
                             WHERE trip_id = $1 AND status IN ('pending', 'valid', 'validated')",
                        )
                        .bind(trip_id),
                    )
                    .await?;
                let wanted = i64::try_from(legs.len()).unwrap_or(i64::MAX);
                if live.saturating_add(wanted) > i64::from(seats) {
                    return refuse("trip_full");
                }
                let wanted_seats: Vec<i16> = tickets
                    .iter()
                    .filter_map(|t| t.seat().map(SeatNo::number))
                    .collect();
                let taken: bool = tx
                    .fetch_scalar(
                        sqlx::query_scalar(
                            "SELECT EXISTS (SELECT 1 FROM retail.transit_tickets \
                             WHERE trip_id = $1 AND seat_no = ANY($2) \
                               AND status IN ('pending', 'valid', 'validated'))",
                        )
                        .bind(trip_id)
                        .bind(&wanted_seats),
                    )
                    .await?;
                if taken {
                    return refuse("seat_taken");
                }
                let total: i64 = fares.iter().map(|(_, amount)| amount).sum();
                let rate: Option<(i16,)> = tx
                    .fetch_optional(sqlx::query_as(
                        "SELECT rate_bp FROM retail.tax_rates \
                         WHERE effective_from <= clock_timestamp() \
                         ORDER BY effective_from DESC, created_at DESC, id DESC LIMIT 1",
                    ))
                    .await?;
                let (tax_rate_bp, tax_minor) = match rate {
                    None => (None, None),
                    Some((bp,)) => {
                        let rate = u16::try_from(bp)
                            .ok()
                            .and_then(TaxRate::from_basis_points)
                            .ok_or_else(|| sqlx::Error::Protocol("tax rate out of range".into()))?;
                        (Some(bp), Some(tax::split(total, rate).tax_minor))
                    }
                };
                let organization = tx.organization_id().as_uuid();
                tx.execute(
                    sqlx::query(
                        "INSERT INTO retail.transit_ticket_sales \
                           (id, organization_id, trip_id, till_session_id, till_id, status, \
                            currency, total_minor, tax_rate_bp, tax_minor, created_by_user_id, \
                            device_ref, cashier_session_ref, created_at, version) \
                         VALUES ($1, $2, $3, $4, $5, 'open', $6, $7, $8, $9, $10, $11, $12, \
                                 clock_timestamp(), 1)",
                    )
                    .bind(sale_id)
                    .bind(organization)
                    .bind(trip_id)
                    .bind(session_id)
                    .bind(till)
                    .bind(currency.as_str())
                    .bind(total)
                    .bind(tax_rate_bp)
                    .bind(tax_minor)
                    .bind(user)
                    .bind(device)
                    .bind(session_ref),
                )
                .await?;
                for (no, (ticket, (fare_id, amount))) in tickets.iter().zip(&fares).enumerate() {
                    let leg = ticket.leg();
                    let ticket_no = i16::try_from(no + 1)
                        .map_err(|_| sqlx::Error::Protocol("too many tickets".into()))?;
                    tx.execute(
                        sqlx::query(
                            "INSERT INTO retail.transit_tickets \
                               (id, organization_id, sale_id, ticket_no, trip_id, origin, \
                                destination, fare_id, currency, amount_minor, status, version, \
                                seat_no) \
                             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, 'pending', 1, \
                                     $11)",
                        )
                        .bind(new_id())
                        .bind(organization)
                        .bind(sale_id)
                        .bind(ticket_no)
                        .bind(trip_id)
                        .bind(leg.origin())
                        .bind(leg.destination())
                        .bind(fare_id)
                        .bind(currency.as_str())
                        .bind(amount)
                        .bind(ticket.seat().map(SeatNo::number)),
                    )
                    .await?;
                }
                Ok(Decision::Commit {
                    result: shown(tx, sale_id).await?,
                    audit: Audit::new("create_ticket_sale", "transit_ticket_sale", sale_id),
                    events: vec![],
                })
            })
        },
    )
    .await
}

/// What a command knows of a ticket sale, read under its locks.
struct LockedSale {
    status: TicketSaleStatus,
    total: Money,
    applied: Money,
    tenders: i64,
    session_id: Uuid,
    session_open: bool,
    session_opener: Uuid,
    creator: Uuid,
    trip_status: String,
}

/// Locks the sale's session, its trip and the sale, in that order; `None`
/// for another till's or another organization's sale.
async fn lock_sale(
    tx: &mut CommandTx<Retail>,
    till: Uuid,
    sale: Uuid,
) -> Result<Option<LockedSale>, sqlx::Error> {
    let found: Option<(Uuid, Uuid)> = tx
        .fetch_optional(
            sqlx::query_as(
                "SELECT till_session_id, trip_id FROM retail.transit_ticket_sales \
                 WHERE id = $1 AND till_id = $2",
            )
            .bind(sale)
            .bind(till),
        )
        .await?;
    let Some((session_id, trip_id)) = found else {
        return Ok(None);
    };
    let (session_state, session_opener): (String, Uuid) = tx
        .fetch_optional(
            sqlx::query_as(
                "SELECT state, opened_by_user_id FROM retail.till_sessions \
                 WHERE id = $1 FOR SHARE",
            )
            .bind(session_id),
        )
        .await?
        .ok_or_else(|| sqlx::Error::Protocol("a ticket sale's session is missing".into()))?;
    // Shared: a trip can't depart while one of its sales is being paid.
    let (trip_status,): (String,) = tx
        .fetch_optional(
            sqlx::query_as("SELECT status FROM retail.transit_trips WHERE id = $1 FOR SHARE")
                .bind(trip_id),
        )
        .await?
        .ok_or_else(|| sqlx::Error::Protocol("a ticket sale's trip is missing".into()))?;
    let (status, total, sale_currency, creator): (String, i64, String, Uuid) = tx
        .fetch_optional(
            sqlx::query_as(
                "SELECT status, total_minor, currency::text, created_by_user_id \
                 FROM retail.transit_ticket_sales WHERE id = $1 FOR UPDATE",
            )
            .bind(sale),
        )
        .await?
        .ok_or_else(|| sqlx::Error::Protocol("a ticket sale vanished".into()))?;
    let (applied, tenders): (i64, i64) = tx
        .fetch_optional(
            sqlx::query_as(
                "SELECT COALESCE(sum(amount_minor), 0)::bigint, count(*) \
                 FROM retail.transit_ticket_tenders WHERE sale_id = $1",
            )
            .bind(sale),
        )
        .await?
        .ok_or(sqlx::Error::RowNotFound)?;
    let currency: Currency = currency(&sale_currency)?;
    Ok(Some(LockedSale {
        status: TicketSaleStatus::parse(&status)
            .map_err(|_| sqlx::Error::Protocol("a ticket sale has an unknown status".into()))?,
        total: Money::new(total, currency),
        applied: Money::new(applied, currency),
        tenders,
        session_id,
        session_open: session_state == "open",
        session_opener,
        creator,
        trip_status,
    }))
}

/// `tender_ticket_sale` (V2; V25): permission `sale.create`, only by the till
/// session's opener at the sale's till (`not_permitted`), by a sale's rules:
/// the client's figures are compared, never trusted (`total_mismatch`,
/// `change_mismatch`, `underpaid`), an amount over what is left is refused
/// (`amount_exceeds_remaining`), and with `split_enabled` off only one cash
/// tender for the whole sale is accepted (`tender_kind_disabled`). Only while
/// the trip is scheduled (`trip_departed`, `trip_cancelled`). A cash tender
/// puts what the till keeps on the session as one `ticket_in` movement. The
/// tender that covers the sale pays it, issues its receipt number from the
/// till's series and makes its tickets valid, and publishes
/// `transit_ticket_sale.completed`. Also refused, stored:
/// `product_not_enabled`, `ticket_sale_not_found` (also another till's or
/// another organization's), `ticket_sale_not_open`, `session_closed`,
/// `too_many_tenders`, `tender_amount_invalid`. Audited as
/// `tender_ticket_sale`, or, for a recorded tender,
/// `record_external_ticket_tender`.
pub async fn tender_ticket_sale(
    pool: &PgPool,
    cashier: &Cashier,
    key: IdempotencyKey,
    correlation_id: &str,
    sale_id: Uuid,
    intent: TenderIntent,
    split_enabled: bool,
) -> Result<Completed, CommandError> {
    let canonical = canonical_tender(sale_id, &intent);
    let recorded = matches!(intent.kind, TenderKind::Recorded { .. });
    let action = if recorded {
        "record_external_ticket_tender"
    } else {
        "tender_ticket_sale"
    };
    let mut command = Command::new(
        "tender_ticket_sale",
        key,
        Fingerprint::new(1, canonical.as_bytes()),
        correlation_id,
    );
    if recorded {
        command = command.sensitive().target("transit_ticket_sale", sale_id);
    }
    let (till, user) = (cashier.till_id(), cashier.user_id());
    CommandTx::run_pos(
        pool,
        cashier,
        CREATE,
        command,
        |tx: &mut CommandTx<Retail>| {
            let intent = intent.clone();
            Box::pin(async move {
                if let Some(refusal) = require_product(tx, Product::Transit).await? {
                    return Ok(refusal);
                }
                let Some(sale) = lock_sale(tx, till, sale_id).await? else {
                    return refuse("ticket_sale_not_found");
                };
                // One person answers for the drawer at cash-up.
                if sale.session_opener != user {
                    return refuse("not_permitted");
                }
                let balance = TicketSaleBalance {
                    status: sale.status,
                    total: sale.total,
                    applied: sale.applied,
                    tenders: sale.tenders,
                };
                let settlement = match settle_ticket_tender(balance, intent.clone(), split_enabled)
                {
                    Ok(settlement) => settlement,
                    Err(refusal) => return refuse(refusal.code()),
                };
                if !sale.session_open {
                    return refuse("session_closed");
                }
                if let Some(code) = not_scheduled(&sale.trip_status) {
                    return refuse(code);
                }

                let organization = tx.organization_id().as_uuid();
                let (origin, method, reference) = match &intent.kind {
                    TenderKind::Cash { .. } => ("cash", None, None),
                    TenderKind::Recorded { method, reference } => (
                        "recorded_external",
                        Some(method.as_str()),
                        reference.as_deref(),
                    ),
                };
                tx.execute(
                    sqlx::query(
                        "INSERT INTO retail.transit_ticket_tenders \
                           (id, organization_id, sale_id, origin, currency, amount_minor, \
                            cash_received_minor, change_minor, method, reference, \
                            recorded_by_user_id, recorded_at) \
                         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, \
                                 clock_timestamp())",
                    )
                    .bind(new_id())
                    .bind(organization)
                    .bind(sale_id)
                    .bind(origin)
                    .bind(settlement.applied.currency().as_str())
                    .bind(settlement.applied.amount_minor())
                    .bind(settlement.received.amount_minor())
                    .bind(settlement.change.amount_minor())
                    .bind(method)
                    .bind(reference)
                    .bind(user),
                )
                .await?;
                if origin == "cash" {
                    tx.execute(
                        sqlx::query(
                            "INSERT INTO retail.cash_movements \
                               (id, organization_id, till_session_id, kind, amount_minor, \
                                source_ref, occurred_at) \
                             VALUES ($1, $2, $3, 'ticket_in', $4, $5, clock_timestamp())",
                        )
                        .bind(new_id())
                        .bind(organization)
                        .bind(sale.session_id)
                        .bind(settlement.applied.amount_minor())
                        .bind(sale_id),
                    )
                    .await?;
                }
                let audit = Audit::new(action, "transit_ticket_sale", sale_id);
                if !settlement.completes {
                    return Ok(Decision::Commit {
                        result: shown(tx, sale_id).await?,
                        audit,
                        events: vec![],
                    });
                }

                let event = complete_ticket_sale(tx, till, sale_id, sale.total).await?;
                Ok(Decision::Commit {
                    result: shown(tx, sale_id).await?,
                    audit,
                    events: vec![event],
                })
            })
        },
    )
    .await
}

/// Pays an open ticket sale its tenders cover: the next receipt number from
/// the till's series, `paid` now, its tickets valid; the event that counts it
/// (an open sale is version 1, paying it is its only other version, however
/// many tenders it took). Shared by a tender and a synced offline sale.
pub(super) async fn complete_ticket_sale(
    tx: &mut CommandTx<Retail>,
    till: Uuid,
    sale_id: Uuid,
    total: Money,
) -> Result<Event, sqlx::Error> {
    let number = issue_receipt_number(tx, till).await?;
    tx.execute(
        sqlx::query(
            "UPDATE retail.transit_ticket_sales \
             SET status = 'paid', receipt_number = $2, \
                 completed_at = clock_timestamp(), version = version + 1 \
             WHERE id = $1",
        )
        .bind(sale_id)
        .bind(number),
    )
    .await?;
    tx.execute(
        sqlx::query(
            "UPDATE retail.transit_tickets SET status = 'valid', version = version + 1 \
             WHERE sale_id = $1",
        )
        .bind(sale_id),
    )
    .await?;
    let (cash_minor, recorded_minor): (i64, i64) = tx
        .fetch_optional(
            sqlx::query_as(
                "SELECT COALESCE(sum(amount_minor) FILTER (WHERE origin = 'cash'), \
                                 0)::bigint, \
                        COALESCE(sum(amount_minor) FILTER \
                                 (WHERE origin = 'recorded_external'), 0)::bigint \
                 FROM retail.transit_ticket_tenders WHERE sale_id = $1",
            )
            .bind(sale_id),
        )
        .await?
        .ok_or(sqlx::Error::RowNotFound)?;
    Ok(Event::new(
        "transit_ticket_sale.completed",
        1,
        "transit_ticket_sale",
        sale_id,
        2,
        json!({
            "sale_id": sale_id,
            "currency": total.currency().as_str(),
            "amount_minor": total.amount_minor(),
            "cash_minor": cash_minor,
            "recorded_external_minor": recorded_minor,
        }),
    ))
}

/// `void_ticket_sale` (V2): permission `sale.create`, at the sale's till, by
/// the cashier who created it or by anyone there holding `till.manage`
/// (Owner, Manager), with a reason (`reason_required`, `reason_too_long`,
/// `reason_invalid`, before the transaction), only before any tender. The
/// sale and its tickets are voided and stay on record; their seats are free.
/// Refusals stored: `product_not_enabled`, `ticket_sale_not_found` (also
/// another till's or another organization's), `ticket_sale_not_open`,
/// `ticket_sale_has_tender`, `void_not_allowed`. Audited.
pub async fn void_ticket_sale(
    pool: &PgPool,
    cashier: &Cashier,
    key: IdempotencyKey,
    correlation_id: &str,
    sale_id: Uuid,
    reason: &str,
) -> Result<Completed, CommandError> {
    let reason = void_reason(reason).map_err(|e| CommandError::Refused(e.code()))?;
    let canonical = format!("{sale_id}|{reason}");
    let command = Command::new(
        "void_ticket_sale",
        key,
        Fingerprint::new(1, canonical.as_bytes()),
        correlation_id,
    );
    let (till, user) = (cashier.till_id(), cashier.user_id());
    CommandTx::run_pos(
        pool,
        cashier,
        CREATE,
        command,
        |tx: &mut CommandTx<Retail>| Box::pin(void_at(tx, till, user, sale_id, reason.clone())),
    )
    .await
}

/// `void_disconnected_ticket_sale` (slice 2c; Mwapsam, 2 Jan 2027): an Owner or Manager
/// voids what a disconnected till left open, so its session can close, on
/// their own phone with a step-up (`step_up_required`) or at another till with
/// their PIN. By [`void_ticket_sale`]'s rules, and `till_still_connected` while the
/// till has an active device.
pub async fn void_disconnected_ticket_sale(
    pool: &PgPool,
    decider: impl Into<Decider<'_>>,
    key: IdempotencyKey,
    correlation_id: &str,
    sale_id: Uuid,
    reason: &str,
) -> Result<Completed, CommandError> {
    let decider = decider.into();
    let reason = void_reason(reason).map_err(|e| CommandError::Refused(e.code()))?;
    let canonical = format!("{sale_id}\n{reason}{}", decider.fingerprint());
    let command = Command::new(
        "void_disconnected_ticket_sale",
        key,
        Fingerprint::new(1, canonical.as_bytes()),
        correlation_id,
    );
    let user = decider.user_id();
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
                        "SELECT till_id FROM retail.transit_ticket_sales WHERE id = $1",
                        sale_id,
                        "ticket_sale_not_found",
                    )
                    .await?;
                    match till {
                        Ok(till) => void_at(tx, till, user, sale_id, reason).await,
                        Err(code) => refuse(code),
                    }
                })
            },
        )
        .await
}

/// The void itself, of a sale of `till`, as [`void_ticket_sale`] says.
async fn void_at(
    tx: &mut CommandTx<Retail>,
    till: Uuid,
    user: Uuid,
    sale_id: Uuid,
    reason: String,
) -> Result<Decision, sqlx::Error> {
    if let Some(refusal) = require_product(tx, Product::Transit).await? {
        return Ok(refusal);
    }
    let Some(sale) = lock_sale(tx, till, sale_id).await? else {
        return refuse("ticket_sale_not_found");
    };
    let creator = sale.creator == user;
    let manages = !creator && holds_till_manage(tx, user).await?;
    if let Err(refusal) = check_may_void(sale.status, sale.tenders, creator, manages) {
        return refuse(refusal.code());
    }
    tx.execute(
        sqlx::query(
            "UPDATE retail.transit_ticket_sales \
                         SET status = 'voided', void_reason = $2, voided_by_user_id = $3, \
                             voided_at = clock_timestamp(), version = version + 1 \
                         WHERE id = $1",
        )
        .bind(sale_id)
        .bind(&reason)
        .bind(user),
    )
    .await?;
    tx.execute(
        sqlx::query(
            "UPDATE retail.transit_tickets SET status = 'voided', \
                         version = version + 1 WHERE sale_id = $1",
        )
        .bind(sale_id),
    )
    .await?;
    Ok(Decision::Commit {
        result: shown(tx, sale_id).await?,
        audit: Audit::new("void_ticket_sale", "transit_ticket_sale", sale_id),
        events: vec![],
    })
}

/// One ticket sale of the cashier's till, as it stands, or none (also for
/// another till's or another organization's). `product_not_enabled` outside
/// Transit.
pub async fn get_ticket_sale(
    pool: &PgPool,
    cashier: &Cashier,
    sale_id: Uuid,
) -> Result<Option<Value>, CommandError> {
    let mut tx = ReadTx::<Retail>::begin_pos(pool, cashier, None).await?;
    require_product_for_read(&mut tx, Product::Transit).await?;
    let text: Option<(String,)> = tx
        .fetch_optional(
            sqlx::query_as(concat!(sale_json!(), " AND x.till_id = $2"))
                .bind(sale_id)
                .bind(cashier.till_id()),
        )
        .await?;
    tx.finish().await?;
    text.map(|(text,)| parse(&text))
        .transpose()
        .map_err(CommandError::Database)
}

async fn shown_ticket(tx: &mut CommandTx<Retail>, ticket: Uuid) -> Result<Value, sqlx::Error> {
    let text: String = tx
        .fetch_scalar(
            sqlx::query_scalar(concat!(
                "SELECT ",
                ticket_object!(),
                "::text",
                ticket_from!(),
                " WHERE k.id = $1"
            ))
            .bind(ticket),
        )
        .await?;
    parse(&text)
}

/// `validate_ticket` (V2): permission `sale.create`, at any till of the
/// organization. A valid ticket is validated once, while its trip is
/// scheduled; the ticket records who, on which device and when. Refusals
/// stored: `product_not_enabled`, `ticket_not_found` (also another
/// organization's), `ticket_already_validated`, `ticket_not_valid` (its sale
/// is open or voided, or the ticket was cancelled by a refund),
/// `ticket_expired` (its trip has departed), `ticket_refund_pending` (a
/// refund of it is requested or authorized). Audited.
pub async fn validate_ticket(
    pool: &PgPool,
    cashier: &Cashier,
    key: IdempotencyKey,
    correlation_id: &str,
    ticket_id: Uuid,
) -> Result<Completed, CommandError> {
    let canonical = ticket_id.to_string();
    let command = Command::new(
        "validate_ticket",
        key,
        Fingerprint::new(1, canonical.as_bytes()),
        correlation_id,
    );
    let (user, device) = (cashier.user_id(), cashier.device_id());
    CommandTx::run_pos(
        pool,
        cashier,
        CREATE,
        command,
        |tx: &mut CommandTx<Retail>| {
            Box::pin(async move {
                if let Some(refusal) = require_product(tx, Product::Transit).await? {
                    return Ok(refusal);
                }
                let found: Option<(Uuid,)> = tx
                    .fetch_optional(
                        sqlx::query_as("SELECT trip_id FROM retail.transit_tickets WHERE id = $1")
                            .bind(ticket_id),
                    )
                    .await?;
                let Some((trip_id,)) = found else {
                    return refuse("ticket_not_found");
                };
                let (trip_status,): (String,) = tx
                    .fetch_optional(
                        sqlx::query_as(
                            "SELECT status FROM retail.transit_trips WHERE id = $1 FOR SHARE",
                        )
                        .bind(trip_id),
                    )
                    .await?
                    .ok_or_else(|| sqlx::Error::Protocol("a ticket's trip is missing".into()))?;
                let (status,): (String,) = tx
                    .fetch_optional(
                        sqlx::query_as(
                            "SELECT status FROM retail.transit_tickets WHERE id = $1 FOR UPDATE",
                        )
                        .bind(ticket_id),
                    )
                    .await?
                    .ok_or_else(|| sqlx::Error::Protocol("a ticket vanished".into()))?;
                let status = TicketStatus::parse(&status)
                    .map_err(|_| sqlx::Error::Protocol("a ticket has an unknown status".into()))?;
                if let Err(refusal) = check_may_validate(status, trip_status != "scheduled") {
                    return refuse(refusal.code());
                }
                if super::transit_ticket_refund::refund_open(tx, ticket_id).await? {
                    return refuse("ticket_refund_pending");
                }
                tx.execute(
                    sqlx::query(
                        "UPDATE retail.transit_tickets \
                         SET status = 'validated', validated_at = clock_timestamp(), \
                             validated_by_user_id = $2, validated_device_ref = $3, \
                             version = version + 1 \
                         WHERE id = $1",
                    )
                    .bind(ticket_id)
                    .bind(user)
                    .bind(device),
                )
                .await?;
                Ok(Decision::Commit {
                    result: shown_ticket(tx, ticket_id).await?,
                    audit: Audit::new("validate_ticket", "transit_ticket", ticket_id),
                    events: vec![],
                })
            })
        },
    )
    .await
}

/// One ticket, for a member holding `sale.read` or any till of the
/// organization (a conductor checks a ticket before validating it). Refused
/// `product_not_enabled` outside Transit and `ticket_not_found` for a ticket
/// the organization doesn't have.
pub async fn read_ticket(
    pool: &PgPool,
    reader: SaleReader<'_>,
    ticket_id: Uuid,
) -> Result<Value, CommandError> {
    let mut tx = match reader {
        SaleReader::Member(signed_in) => {
            ReadTx::<Retail>::begin_member(pool, signed_in, Some("sale.read")).await?
        }
        SaleReader::Terminal(cashier) => ReadTx::<Retail>::begin_pos(pool, cashier, None).await?,
    };
    require_product_for_read(&mut tx, Product::Transit).await?;
    let row: Option<(String,)> = tx
        .fetch_optional(
            sqlx::query_as(concat!(
                "SELECT ",
                ticket_object!(),
                "::text",
                ticket_from!(),
                " WHERE k.id = $1"
            ))
            .bind(ticket_id),
        )
        .await?;
    tx.finish().await?;
    let Some((text,)) = row else {
        return Err(CommandError::Refused("ticket_not_found"));
    };
    parse(&text).map_err(CommandError::Database)
}
