//! Offline ticket sales (04 §8.4; V2 and V17 for Transit, decided by Mwapsam
//! 27 Dec 2026). A device sells cash tickets without a connection and syncs
//! each sale: `sync_ticket_sale` makes it a paid sale on arrival when every
//! check passes, or holds it whole for an Owner or Manager, who accepts it
//! (`accept_held_ticket_sale`) or rejects it (`reject_held_ticket_sale`).
//! The rules for why a sale is held are in `domain::transit_offline`.
//!
//! A ticket the passenger boarded when it was sold arrives validated, at the
//! time it was sold, by the cashier who synced it on the device that sold
//! it. An offline sale's tickets are at the price the device charged; their
//! fare is the one in force when the sale was made when that is what was
//! charged, and none otherwise. The tax rate is the one in force when the
//! sale was made.
//!
//! Lock order (TX-6): the device's references, the till session, the trip,
//! then the till (for the receipt number).

use scanpay_tx::{
    Audit, Cashier, Command, CommandError, CommandTx, Completed, Decision, Fingerprint,
    domain::Retail,
};
use scanpay_types::{Currency, IdempotencyKey, Money, Product, new_id};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use super::decider::Decider;
use super::offline::{
    HeldPage, MadeIn, begin_queue, decisions, dropped_by, lock_device_references, made_in,
    maker_of, makers_session, possible_makers, presumed_maker, review_reason, session_named,
    sole_active_member,
};
use super::organization_product::require_product;
use super::sale::{SaleReader, currency};
use super::transit_ticket::{complete_ticket_sale, shown};
use crate::domain::offline::{OfflineRefusal, check_offline_sale, check_provisional_reference};
use crate::domain::sale::{
    Balance, ClientFigures, SaleState, TenderIntent, TenderKind, settle_tender, void_reason,
};
use crate::domain::tax::{self, TaxRate};
use crate::domain::transit::{Leg, SeatNo, TicketRequest};
use crate::domain::transit_offline::{SyncFacts, TripAtSync, hold_reasons};
use crate::domain::transit_ticket::{check_seats, check_ticket_count};

const CREATE: &str = "sale.create";
const REVIEW: &str = "sync.review";
/// The most a ticket may cost, as for a fare.
const AMOUNT_MAX: i64 = 100_000_000;

/// One ticket of an offline sale: its stops, its seat on a numbered trip
/// (optional offline), the price the device charged and whether the
/// passenger boarded when it was sold.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OfflineTicket {
    pub leg: Leg,
    pub seat: Option<SeatNo>,
    pub amount_minor: i64,
    pub boarded: bool,
}

/// A cash ticket sale a device made offline, as it syncs it: the id it made
/// (a UUID v7, its idempotency key), the trip, the tickets, when it says it
/// was made (Unix milliseconds), the provisional reference it printed and
/// the cash figures it showed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OfflineTicketSale {
    pub sale_id: Uuid,
    pub trip_id: Uuid,
    pub tickets: Vec<OfflineTicket>,
    pub made_at_ms: i64,
    pub provisional_ref: String,
    pub figures: ClientFigures,
    /// The till session it was made in, as the app kept it with the sale;
    /// none from an app that doesn't send one.
    pub till_session_id: Option<Uuid>,
}

fn refuse(code: &'static str) -> Result<Decision, sqlx::Error> {
    Ok(Decision::Refuse { code })
}

/// The trip as a sync or an acceptance reads it, locked.
struct Trip {
    status: String,
    route_id: Uuid,
    seats: i16,
    stop_count: i16,
    numbered: bool,
    departed_at_ms: Option<i64>,
}

async fn lock_trip(tx: &mut CommandTx<Retail>, trip_id: Uuid) -> Result<Option<Trip>, sqlx::Error> {
    let row: Option<(String, Uuid, i16, i16, bool, Option<i64>)> = tx
        .fetch_optional(
            sqlx::query_as(
                "SELECT t.status, t.route_id, t.seats, r.stop_count, t.numbered_seats, \
                        (extract(epoch FROM t.departed_at) * 1000)::bigint \
                 FROM retail.transit_trips t \
                 JOIN retail.transit_routes r \
                   ON r.organization_id = t.organization_id AND r.id = t.route_id \
                 WHERE t.id = $1 FOR UPDATE OF t",
            )
            .bind(trip_id),
        )
        .await?;
    Ok(row.map(
        |(status, route_id, seats, stop_count, numbered, departed_at_ms)| Trip {
            status,
            route_id,
            seats,
            stop_count,
            numbered,
            departed_at_ms,
        },
    ))
}

/// The fare in force for `leg` on `route` when the sale was made: its id,
/// amount and currency.
async fn fare_then(
    tx: &mut CommandTx<Retail>,
    route: Uuid,
    leg: Leg,
    made_at_ms: i64,
) -> Result<Option<(Uuid, i64, String)>, sqlx::Error> {
    tx.fetch_optional(
        sqlx::query_as(
            "SELECT id, amount_minor, currency::text FROM retail.transit_fares \
             WHERE route_id = $1 AND origin = $2 AND destination = $3 \
               AND cancelled_at IS NULL \
               AND effective_from <= to_timestamp($4::double precision / 1000.0) \
             ORDER BY effective_from DESC, created_at DESC, id DESC LIMIT 1",
        )
        .bind(route)
        .bind(leg.origin())
        .bind(leg.destination())
        .bind(made_at_ms),
    )
    .await
}

/// Each ticket's fare when the sale was made, when it is what the device
/// charged (`None` otherwise), and whether any ticket differs from it.
async fn fares_then(
    tx: &mut CommandTx<Retail>,
    route: Uuid,
    tickets: &[OfflineTicket],
    made_at_ms: i64,
    sale_currency: Currency,
) -> Result<(Vec<Option<Uuid>>, bool), sqlx::Error> {
    let mut fares = Vec::with_capacity(tickets.len());
    let mut changed = false;
    for ticket in tickets {
        match fare_then(tx, route, ticket.leg, made_at_ms).await? {
            Some((id, amount, fare_currency))
                if amount == ticket.amount_minor && fare_currency == sale_currency.as_str() =>
            {
                fares.push(Some(id));
            }
            _ => {
                fares.push(None);
                changed = true;
            }
        }
    }
    Ok((fares, changed))
}

async fn live_tickets(tx: &mut CommandTx<Retail>, trip: Uuid) -> Result<i64, sqlx::Error> {
    tx.fetch_scalar(
        sqlx::query_scalar(
            "SELECT count(*) FROM retail.transit_tickets \
             WHERE trip_id = $1 AND status IN ('pending', 'valid', 'validated')",
        )
        .bind(trip),
    )
    .await
}

async fn seats_taken(
    tx: &mut CommandTx<Retail>,
    trip: Uuid,
    seats: &[i16],
) -> Result<Vec<i16>, sqlx::Error> {
    let rows: Vec<(i16,)> = tx
        .fetch_all(
            sqlx::query_as(
                "SELECT seat_no FROM retail.transit_tickets \
             WHERE trip_id = $1 AND seat_no = ANY($2) \
               AND status IN ('pending', 'valid', 'validated')",
            )
            .bind(trip)
            .bind(seats),
        )
        .await?;
    Ok(rows.into_iter().map(|(seat,)| seat).collect())
}

/// What recording a paid offline sale needs.
struct Recording<'a> {
    sale_id: Uuid,
    trip_id: Uuid,
    session_id: Uuid,
    till_id: Uuid,
    user_id: Uuid,
    device_ref: Uuid,
    cashier_session_ref: Uuid,
    currency: Currency,
    made_at_ms: i64,
    provisional_ref: &'a str,
    flags: &'a [&'a str],
    /// Each ticket, its fare (when charged) and its seat (when kept).
    tickets: Vec<(OfflineTicket, Option<Uuid>, Option<i16>)>,
    cash_received: i64,
    change: i64,
}

/// Records the sale as made offline and pays it in cash: the sale, its mark,
/// its tickets, its tender and the cash kept, its receipt, and its boarded
/// tickets validated when it was made. Returns the event that counts it.
async fn record_paid(
    tx: &mut CommandTx<Retail>,
    sale: Recording<'_>,
) -> Result<scanpay_tx::Event, sqlx::Error> {
    let organization = tx.organization_id().as_uuid();
    let total: i64 = sale.tickets.iter().map(|(t, _, _)| t.amount_minor).sum();
    let rate: Option<(i16,)> = tx
        .fetch_optional(
            sqlx::query_as(
                "SELECT rate_bp FROM retail.tax_rates \
                 WHERE effective_from <= to_timestamp($1::double precision / 1000.0) \
                 ORDER BY effective_from DESC, created_at DESC, id DESC LIMIT 1",
            )
            .bind(sale.made_at_ms),
        )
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
    tx.execute(
        sqlx::query(
            "INSERT INTO retail.transit_ticket_sales \
               (id, organization_id, trip_id, till_session_id, till_id, status, currency, \
                total_minor, tax_rate_bp, tax_minor, created_by_user_id, device_ref, \
                cashier_session_ref, created_at, version) \
             VALUES ($1, $2, $3, $4, $5, 'open', $6, $7, $8, $9, $10, $11, $12, \
                     to_timestamp($13::double precision / 1000.0), 1)",
        )
        .bind(sale.sale_id)
        .bind(organization)
        .bind(sale.trip_id)
        .bind(sale.session_id)
        .bind(sale.till_id)
        .bind(sale.currency.as_str())
        .bind(total)
        .bind(tax_rate_bp)
        .bind(tax_minor)
        .bind(sale.user_id)
        .bind(sale.device_ref)
        .bind(sale.cashier_session_ref)
        .bind(sale.made_at_ms),
    )
    .await?;
    let flags: Vec<String> = sale.flags.iter().map(|f| (*f).to_owned()).collect();
    tx.execute(
        sqlx::query(
            "INSERT INTO retail.transit_offline_ticket_sales \
               (organization_id, sale_id, device_ref, till_id, provisional_ref, made_at, \
                synced_at, flags) \
             VALUES ($1, $2, $3, $4, $5, to_timestamp($6::double precision / 1000.0), \
                     clock_timestamp(), $7)",
        )
        .bind(organization)
        .bind(sale.sale_id)
        .bind(sale.device_ref)
        .bind(sale.till_id)
        .bind(sale.provisional_ref)
        .bind(sale.made_at_ms)
        .bind(&flags),
    )
    .await?;
    let mut boarded = Vec::new();
    for (no, (ticket, fare, seat)) in sale.tickets.iter().enumerate() {
        let id = new_id();
        let ticket_no =
            i16::try_from(no + 1).map_err(|_| sqlx::Error::Protocol("too many tickets".into()))?;
        tx.execute(
            sqlx::query(
                "INSERT INTO retail.transit_tickets \
                   (id, organization_id, sale_id, ticket_no, trip_id, origin, destination, \
                    fare_id, currency, amount_minor, status, version, seat_no) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, 'pending', 1, $11)",
            )
            .bind(id)
            .bind(organization)
            .bind(sale.sale_id)
            .bind(ticket_no)
            .bind(sale.trip_id)
            .bind(ticket.leg.origin())
            .bind(ticket.leg.destination())
            .bind(fare)
            .bind(sale.currency.as_str())
            .bind(ticket.amount_minor)
            .bind(seat),
        )
        .await?;
        if ticket.boarded {
            boarded.push(id);
        }
    }
    tx.execute(
        sqlx::query(
            "INSERT INTO retail.transit_ticket_tenders \
               (id, organization_id, sale_id, origin, currency, amount_minor, \
                cash_received_minor, change_minor, recorded_by_user_id, recorded_at) \
             VALUES ($1, $2, $3, 'cash', $4, $5, $6, $7, $8, clock_timestamp())",
        )
        .bind(new_id())
        .bind(organization)
        .bind(sale.sale_id)
        .bind(sale.currency.as_str())
        .bind(total)
        .bind(sale.cash_received)
        .bind(sale.change)
        .bind(sale.user_id),
    )
    .await?;
    tx.execute(
        sqlx::query(
            "INSERT INTO retail.cash_movements \
               (id, organization_id, till_session_id, kind, amount_minor, source_ref, \
                occurred_at) \
             VALUES ($1, $2, $3, 'ticket_in', $4, $5, clock_timestamp())",
        )
        .bind(new_id())
        .bind(organization)
        .bind(sale.session_id)
        .bind(total)
        .bind(sale.sale_id),
    )
    .await?;
    let event = complete_ticket_sale(
        tx,
        sale.till_id,
        sale.sale_id,
        Money::new(total, sale.currency),
    )
    .await?;
    if !boarded.is_empty() {
        tx.execute(
            sqlx::query(
                "UPDATE retail.transit_tickets SET status = 'validated', \
                   validated_at = to_timestamp($2::double precision / 1000.0), \
                   validated_by_user_id = $3, validated_device_ref = $4, \
                   version = version + 1 \
                 WHERE id = ANY($1)",
            )
            .bind(&boarded)
            .bind(sale.made_at_ms)
            .bind(sale.user_id)
            .bind(sale.device_ref),
        )
        .await?;
    }
    Ok(event)
}

/// `sync_ticket_sale` (V2, V17): permission `sale.create`, at a till, cash
/// only, keyed by the sale id. Refused before the transaction, not stored:
/// `ticket_count_invalid`, `made_at_invalid` (more than 2 minutes ahead of
/// the server's clock; a retry can pass). Stored refusals:
/// `product_not_enabled`, `sale_id_invalid`, `provisional_reference_invalid`,
/// `provisional_reference_taken`, `trip_not_found`, `stop_not_on_route`,
/// `seat_not_numbered`, `seat_out_of_range`, `seat_repeated`,
/// `amount_out_of_range`, and the cash codes (`total_mismatch`,
/// `change_mismatch`, `underpaid`). Otherwise the sale is paid on arrival, or
/// held with its reasons (`held_for_review`). Audited as `sync_ticket_sale`
/// or `hold_ticket_sale`.
pub async fn sync_ticket_sale(
    pool: &PgPool,
    cashier: &Cashier,
    correlation_id: &str,
    sale: &OfflineTicketSale,
) -> Result<Completed, CommandError> {
    let clock_ms: i64 =
        sqlx::query_scalar("SELECT (extract(epoch FROM clock_timestamp()) * 1000)::bigint")
            .fetch_one(pool)
            .await?;
    check_ticket_count(sale.tickets.len()).map_err(|e| CommandError::Refused(e.code()))?;
    if check_offline_sale(sale.sale_id, sale.made_at_ms, clock_ms)
        == Err(OfflineRefusal::MadeAtInvalid)
    {
        return Err(CommandError::Refused(OfflineRefusal::MadeAtInvalid.code()));
    }
    let key: IdempotencyKey = sale
        .sale_id
        .to_string()
        .parse()
        .map_err(|_| CommandError::Refused("sale_id_invalid"))?;
    let mut canonical = format!(
        "{}|{}|{}|{}|{}|{}|{}",
        sale.sale_id,
        sale.trip_id,
        sale.made_at_ms,
        sale.provisional_ref,
        sale.figures.payable.amount_minor(),
        sale.figures.cash_received.amount_minor(),
        sale.figures.change.amount_minor(),
    );
    for t in &sale.tickets {
        canonical.push_str(&format!(
            "|{}-{}@{}:{}:{}",
            t.leg.origin(),
            t.leg.destination(),
            t.seat.map_or(0, SeatNo::number),
            t.amount_minor,
            u8::from(t.boarded)
        ));
    }
    canonical.push_str(&session_named(sale.till_session_id));
    let command = Command::new(
        "sync_ticket_sale",
        key,
        Fingerprint::new(1, canonical.as_bytes()),
        correlation_id,
    );
    let (till, device, session_ref, user) = (
        cashier.till_id(),
        cashier.device_id(),
        cashier.cashier_session_id(),
        cashier.user_id(),
    );
    CommandTx::run_pos(
        pool,
        cashier,
        CREATE,
        command,
        |tx: &mut CommandTx<Retail>| {
            let sale = sale.clone();
            Box::pin(async move {
                if let Some(refusal) = require_product(tx, Product::Transit).await? {
                    return Ok(refusal);
                }
                lock_device_references(tx, device).await?;
                let too_old = match check_offline_sale(sale.sale_id, sale.made_at_ms, clock_ms) {
                    Ok(()) => false,
                    Err(OfflineRefusal::SaleTooOld) => true,
                    Err(e) => return refuse(e.code()),
                };
                let MadeIn {
                    session: open_session,
                    named,
                    unverified,
                } = made_in(tx, till, user, sale.made_at_ms, sale.till_session_id).await?;
                let sale_currency =
                    open_session.map_or_else(|| sale.figures.payable.currency(), |(_, c)| c);
                let till_code: String = tx
                    .fetch_scalar(
                        sqlx::query_scalar("SELECT code FROM retail.tills WHERE id = $1")
                            .bind(till),
                    )
                    .await?;
                if let Err(e) = check_provisional_reference(&sale.provisional_ref, &till_code) {
                    return refuse(e.code());
                }
                let taken: bool = tx
                    .fetch_scalar(
                        sqlx::query_scalar(
                            "SELECT EXISTS (SELECT 1 FROM retail.transit_offline_ticket_sales \
                                            WHERE device_ref = $1 AND provisional_ref = $2) \
                                 OR EXISTS (SELECT 1 FROM retail.transit_held_ticket_sales \
                                            WHERE device_ref = $1 AND provisional_ref = $2)",
                        )
                        .bind(device)
                        .bind(&sale.provisional_ref),
                    )
                    .await?;
                if taken {
                    return refuse("provisional_reference_taken");
                }
                let Some(trip) = lock_trip(tx, sale.trip_id).await? else {
                    return refuse("trip_not_found");
                };
                if sale
                    .tickets
                    .iter()
                    .any(|t| t.leg.destination() > trip.stop_count)
                {
                    return refuse("stop_not_on_route");
                }
                let requests: Vec<TicketRequest> = sale
                    .tickets
                    .iter()
                    .filter(|t| !trip.numbered || t.seat.is_some())
                    .map(|t| TicketRequest::new(t.leg, t.seat))
                    .collect();
                if let Err(refusal) = check_seats(trip.numbered, trip.seats, &requests) {
                    return refuse(refusal.code());
                }
                if sale
                    .tickets
                    .iter()
                    .any(|t| !(1..=AMOUNT_MAX).contains(&t.amount_minor))
                {
                    return refuse("amount_out_of_range");
                }
                let total: i64 = sale.tickets.iter().map(|t| t.amount_minor).sum();
                let intent = TenderIntent {
                    payable: sale.figures.payable,
                    amount: None,
                    kind: TenderKind::Cash {
                        received: sale.figures.cash_received,
                        change: sale.figures.change,
                    },
                };
                let balance = Balance {
                    state: SaleState::Open,
                    payable: Money::new(total, sale_currency),
                    applied: Money::new(0, sale_currency),
                    tenders: 0,
                };
                if let Err(e) = settle_tender(balance, intent, false) {
                    return refuse(e.code());
                }

                let (fares, fare_changed) = fares_then(
                    tx,
                    trip.route_id,
                    &sale.tickets,
                    sale.made_at_ms,
                    sale_currency,
                )
                .await?;
                let live = live_tickets(tx, sale.trip_id).await?;
                let wanted = i64::try_from(sale.tickets.len()).unwrap_or(i64::MAX);
                let seats: Vec<i16> = sale
                    .tickets
                    .iter()
                    .filter_map(|t| t.seat.map(SeatNo::number))
                    .collect();
                let seat_taken = !seats_taken(tx, sale.trip_id, &seats).await?.is_empty();
                let trip_at_sync = match trip.status.as_str() {
                    "departed" => TripAtSync::Departed {
                        made_before: trip
                            .departed_at_ms
                            .is_some_and(|departed| sale.made_at_ms < departed),
                    },
                    "cancelled" => TripAtSync::Cancelled,
                    _ => TripAtSync::Scheduled,
                };
                let sale_exists: bool = tx
                    .fetch_scalar(
                        sqlx::query_scalar(
                            "SELECT EXISTS (SELECT 1 FROM retail.transit_ticket_sales \
                                            WHERE id = $1) \
                                 OR EXISTS (SELECT 1 FROM retail.transit_held_ticket_sales \
                                            WHERE sale_id = $1)",
                        )
                        .bind(sale.sale_id),
                    )
                    .await?;
                let reasons = hold_reasons(SyncFacts {
                    too_old,
                    fare_changed,
                    over_capacity: live.saturating_add(wanted) > i64::from(trip.seats),
                    seat_taken,
                    trip: trip_at_sync,
                    all_boarded: sale.tickets.iter().all(|t| t.boarded),
                    session_open: open_session.is_some(),
                    made_by_unverified: unverified,
                    sale_exists,
                });

                if !reasons.is_empty() {
                    let tickets = Value::Array(
                        sale.tickets
                            .iter()
                            .map(|t| {
                                json!({
                                    "origin": t.leg.origin(),
                                    "destination": t.leg.destination(),
                                    "seat": t.seat.map(SeatNo::number),
                                    "amount_minor": t.amount_minor,
                                    "boarded": t.boarded,
                                })
                            })
                            .collect(),
                    );
                    let reason_list: Vec<String> =
                        reasons.iter().map(|r| (*r).to_owned()).collect();
                    tx.execute(
                        sqlx::query(
                            "INSERT INTO retail.transit_held_ticket_sales \
                               (organization_id, sale_id, trip_id, device_ref, till_id, \
                                synced_by_user_id, cashier_session_ref, provisional_ref, \
                                made_at, held_at, reasons, currency, tickets, payable_minor, \
                                cash_received_minor, change_minor, till_session_ref) \
                             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, \
                                     to_timestamp($9::double precision / 1000.0), \
                                     clock_timestamp(), $10, $11, $12, $13, $14, $15, $16)",
                        )
                        .bind(tx.organization_id().as_uuid())
                        .bind(sale.sale_id)
                        .bind(sale.trip_id)
                        .bind(device)
                        .bind(till)
                        .bind(user)
                        .bind(session_ref)
                        .bind(&sale.provisional_ref)
                        .bind(sale.made_at_ms)
                        .bind(&reason_list)
                        .bind(sale_currency.as_str())
                        .bind(&tickets)
                        .bind(total)
                        .bind(sale.figures.cash_received.amount_minor())
                        .bind(sale.figures.change.amount_minor())
                        .bind(named),
                    )
                    .await?;
                    return Ok(Decision::Commit {
                        result: json!({
                            "status": "held_for_review",
                            "sale_id": sale.sale_id,
                            "reasons": reasons,
                            "provisional_reference": sale.provisional_ref,
                            "made_at_ms": sale.made_at_ms,
                        }),
                        audit: Audit::new("hold_ticket_sale", "held_ticket_sale", sale.sale_id),
                        events: vec![],
                    });
                }

                let Some((session_id, _)) = open_session else {
                    return Err(sqlx::Error::RowNotFound);
                };
                let event = record_paid(
                    tx,
                    Recording {
                        sale_id: sale.sale_id,
                        trip_id: sale.trip_id,
                        session_id,
                        till_id: till,
                        user_id: user,
                        device_ref: device,
                        cashier_session_ref: session_ref,
                        currency: sale_currency,
                        made_at_ms: sale.made_at_ms,
                        provisional_ref: &sale.provisional_ref,
                        flags: &[],
                        tickets: sale
                            .tickets
                            .iter()
                            .zip(fares)
                            .map(|(t, fare)| (*t, fare, t.seat.map(SeatNo::number)))
                            .collect(),
                        cash_received: sale.figures.cash_received.amount_minor(),
                        change: sale.figures.change.amount_minor(),
                    },
                )
                .await?;
                Ok(Decision::Commit {
                    result: shown(tx, sale.sale_id).await?,
                    audit: Audit::new("sync_ticket_sale", "transit_ticket_sale", sale.sale_id),
                    events: vec![event],
                })
            })
        },
    )
    .await
}

/// A held ticket sale as a decision reads it.
#[derive(sqlx::FromRow)]
struct Held {
    status: String,
    trip_id: Uuid,
    till_id: Uuid,
    device_ref: Uuid,
    synced_by_user_id: Uuid,
    cashier_session_ref: Uuid,
    provisional_ref: String,
    made_at_ms: i64,
    reasons: Vec<String>,
    currency: String,
    tickets: Value,
    cash_received_minor: i64,
    change_minor: i64,
    till_session_ref: Option<Uuid>,
    possible_makers: Vec<Uuid>,
    maker: Option<Uuid>,
}

const HELD: &str = concat!(
    "SELECT h.status, h.trip_id, h.till_id, h.device_ref, h.synced_by_user_id, \
            h.cashier_session_ref, h.provisional_ref, \
            (extract(epoch FROM h.made_at) * 1000)::bigint AS made_at_ms, h.reasons, \
            h.currency::text AS currency, h.tickets, h.cash_received_minor, h.change_minor, \
            h.till_session_ref, ",
    possible_makers!(),
    " AS possible_makers, ",
    presumed_maker!(),
    " AS maker FROM retail.transit_held_ticket_sales h \
     WHERE h.sale_id = $1 FOR UPDATE OF h"
);

/// Reads the held sale and checks the reviewer may decide it: the refusal
/// code when not.
async fn held_for_review(
    tx: &mut CommandTx<Retail>,
    sale_id: Uuid,
    reviewer: Uuid,
) -> Result<Result<(Held, bool), &'static str>, sqlx::Error> {
    let held: Option<Held> = tx
        .fetch_optional(sqlx::query_as(HELD).bind(sale_id))
        .await?;
    let Some(held) = held else {
        return Ok(Err("held_sale_not_found"));
    };
    if held.status != "held" {
        return Ok(Err("held_sale_not_open"));
    }
    let self_reviewed = held.synced_by_user_id == reviewer;
    if self_reviewed && !sole_active_member(tx).await? {
        return Ok(Err("self_review"));
    }
    Ok(Ok((held, self_reviewed)))
}

fn held_tickets(tickets: &Value) -> Result<Vec<OfflineTicket>, sqlx::Error> {
    let malformed = || sqlx::Error::Protocol("a held ticket is malformed".into());
    tickets
        .as_array()
        .ok_or_else(malformed)?
        .iter()
        .map(|t| {
            let stop = |field: &str| t[field].as_i64();
            let leg = Leg::parse(stop("origin")?, stop("destination")?).ok()?;
            let seat = match t["seat"].as_i64() {
                None => None,
                Some(n) => Some(SeatNo::parse(n).ok()?),
            };
            Some(OfflineTicket {
                leg,
                seat,
                amount_minor: t["amount_minor"].as_i64()?,
                boarded: t["boarded"].as_bool()?,
            })
        })
        .collect::<Option<_>>()
        .ok_or_else(malformed)
}

/// `accept_held_ticket_sale` (V17): permission `sync.review` (Owner,
/// Manager), sensitive, keyed by the caller's `Idempotency-Key`. The held
/// sale becomes a paid ticket sale at the prices the device charged and its
/// cash figures, made by the cashier who synced it, its cash on the till's
/// session open now, its reasons kept as its flags. It may take the trip
/// over its seats; a seat another live ticket now holds is dropped. Stored
/// refusals: `product_not_enabled`, `held_sale_not_found` (also another
/// organization's), `held_sale_not_open`, `self_review` (the member who
/// synced it, unless the only active member), `sale_exists` (the id is
/// already a ticket sale: reject this one), `session_closed` (the till has no
/// open session: open one, then accept), `session_not_makers`,
/// `till_in_another_branch`,
/// `maker_unclear` and `not_a_possible_maker` (its cash goes only on a session
/// opened by the cashier who made it, whom the reviewer names with `made_by`
/// when that isn't clear, as for a Retail sale), `owner_required` and
/// `step_up_required` (as for a Retail sale). Audited.
pub async fn accept_held_ticket_sale(
    pool: &PgPool,
    decider: impl Into<Decider<'_>>,
    key: IdempotencyKey,
    correlation_id: &str,
    sale_id: Uuid,
    made_by: Option<Uuid>,
) -> Result<Completed, CommandError> {
    let decider = decider.into();
    let canonical = format!(
        "{sale_id}{}{}",
        decisions(None, made_by),
        decider.fingerprint()
    );
    let command = Command::new(
        "accept_held_ticket_sale",
        key,
        Fingerprint::new(1, canonical.as_bytes()),
        correlation_id,
    )
    .sensitive()
    .target("held_ticket_sale", sale_id);
    let reviewer = decider.user_id();
    decider
        .run(pool, REVIEW, command, move |tx: &mut CommandTx<Retail>| {
            Box::pin(async move {
                if let Some(refusal) = require_product(tx, Product::Transit).await? {
                    return Ok(refusal);
                }
                let (held, self_reviewed) = match held_for_review(tx, sale_id, reviewer).await? {
                    Ok(found) => found,
                    Err(code) => return refuse(code),
                };
                lock_device_references(tx, held.device_ref).await?;
                let exists: bool = tx
                    .fetch_scalar(
                        sqlx::query_scalar(
                            "SELECT EXISTS (SELECT 1 FROM retail.transit_ticket_sales \
                                            WHERE id = $1)",
                        )
                        .bind(sale_id),
                    )
                    .await?;
                if exists {
                    return refuse("sale_exists");
                }
                let found =
                    maker_of(tx, &held.possible_makers, held.maker, made_by, reviewer).await?;
                let maker = match found {
                    Ok(maker) => maker,
                    Err(code) => return refuse(code),
                };
                let found = makers_session(
                    tx,
                    held.till_id,
                    maker,
                    held.made_at_ms,
                    held.till_session_ref,
                )
                .await?;
                let (session_id, _) = match found {
                    Ok(session) => session,
                    Err(code) => return refuse(code),
                };
                let Some(trip) = lock_trip(tx, held.trip_id).await? else {
                    return Err(sqlx::Error::RowNotFound);
                };
                let sale_currency = currency(&held.currency)?;
                let tickets = held_tickets(&held.tickets)?;
                let (fares, _) =
                    fares_then(tx, trip.route_id, &tickets, held.made_at_ms, sale_currency).await?;
                let wanted: Vec<i16> = tickets
                    .iter()
                    .filter_map(|t| t.seat.map(SeatNo::number))
                    .collect();
                let taken = seats_taken(tx, held.trip_id, &wanted).await?;
                let flags: Vec<&str> = held
                    .reasons
                    .iter()
                    .map(String::as_str)
                    .filter(|r| *r != "sale_exists")
                    .collect();
                let event = record_paid(
                    tx,
                    Recording {
                        sale_id,
                        trip_id: held.trip_id,
                        session_id,
                        till_id: held.till_id,
                        user_id: maker,
                        device_ref: held.device_ref,
                        cashier_session_ref: held.cashier_session_ref,
                        currency: sale_currency,
                        made_at_ms: held.made_at_ms,
                        provisional_ref: &held.provisional_ref,
                        flags: &flags,
                        tickets: tickets
                            .iter()
                            .zip(fares)
                            .map(|(t, fare)| {
                                let seat = t
                                    .seat
                                    .map(SeatNo::number)
                                    .filter(|s| trip.numbered && !taken.contains(s));
                                (*t, fare, seat)
                            })
                            .collect(),
                        cash_received: held.cash_received_minor,
                        change: held.change_minor,
                    },
                )
                .await?;
                tx.execute(
                    sqlx::query(
                        "UPDATE retail.transit_held_ticket_sales SET status = 'accepted', \
                           resolved_by_user_id = $2, resolved_at = clock_timestamp(), \
                           version = version + 1 WHERE sale_id = $1",
                    )
                    .bind(sale_id)
                    .bind(reviewer),
                )
                .await?;
                let audit = Audit::new("accept_held_ticket_sale", "held_ticket_sale", sale_id);
                Ok(Decision::Commit {
                    result: shown(tx, sale_id).await?,
                    audit: match review_reason(self_reviewed, made_by) {
                        Some(reason) => audit.reason(reason),
                        None => audit,
                    },
                    events: vec![event],
                })
            })
        })
        .await
}

/// `reject_held_ticket_sale` (V17): permission `sync.review`, sensitive,
/// with a reason of 1 to 200 characters (`reason_required`,
/// `reason_too_long`, `reason_invalid`, refused before the transaction). The
/// held sale stays a record with who rejected it, when and why, and never
/// becomes a sale: no receipt, cash or tickets. Stored refusals:
/// `product_not_enabled`, `held_sale_not_found`, `held_sale_not_open`,
/// `self_review` (also one who may have made it while someone else could
/// review it, as for a Retail sale), `owner_required`, `step_up_required`.
/// Audited.
pub async fn reject_held_ticket_sale(
    pool: &PgPool,
    decider: impl Into<Decider<'_>>,
    key: IdempotencyKey,
    correlation_id: &str,
    sale_id: Uuid,
    reason: &str,
) -> Result<Completed, CommandError> {
    let reason = void_reason(reason).map_err(|e| CommandError::Refused(e.code()))?;
    let decider = decider.into();
    let canonical = format!("{sale_id}\n{reason}{}", decider.fingerprint());
    let command = Command::new(
        "reject_held_ticket_sale",
        key,
        Fingerprint::new(1, canonical.as_bytes()),
        correlation_id,
    )
    .sensitive()
    .target("held_ticket_sale", sale_id);
    let reviewer = decider.user_id();
    decider
        .run(pool, REVIEW, command, move |tx: &mut CommandTx<Retail>| {
            let reason = reason.clone();
            Box::pin(async move {
                if let Some(refusal) = require_product(tx, Product::Transit).await? {
                    return Ok(refusal);
                }
                let (held, self_reviewed) = match held_for_review(tx, sale_id, reviewer).await? {
                    Ok(found) => found,
                    Err(code) => return refuse(code),
                };
                let possible = &held.possible_makers;
                let note =
                    match dropped_by(tx, possible, held.maker, reviewer, self_reviewed).await? {
                        Ok(note) => note,
                        Err(code) => return refuse(code),
                    };
                tx.execute(
                    sqlx::query(
                        "UPDATE retail.transit_held_ticket_sales SET status = 'rejected', \
                           resolved_by_user_id = $2, resolved_at = clock_timestamp(), \
                           reject_reason = $3, version = version + 1 WHERE sale_id = $1",
                    )
                    .bind(sale_id)
                    .bind(reviewer)
                    .bind(&reason),
                )
                .await?;
                let audit = Audit::new("reject_held_ticket_sale", "held_ticket_sale", sale_id);
                Ok(Decision::Commit {
                    result: json!({
                        "sale_id": sale_id,
                        "status": "rejected",
                        "reject_reason": reason,
                        "provisional_reference": held.provisional_ref,
                        "reasons": held.reasons,
                    }),
                    audit: match note {
                        Some(note) => audit.reason(note.into()),
                        None => audit,
                    },
                    events: vec![],
                })
            })
        })
        .await
}

/// `list_held_ticket_sales` (V17): permission `sync.review`, or a cashier at a
/// till for that till's. Newest first (by
/// sale id, a UUID v7 made when the sale was), a page at a time, optionally
/// only `held`, `accepted` or `rejected` ones. Refused
/// `product_not_enabled` outside Transit.
pub async fn list_held_ticket_sales(
    pool: &PgPool,
    reader: SaleReader<'_>,
    status: Option<&str>,
    after: Option<Uuid>,
    limit: u16,
) -> Result<HeldPage, CommandError> {
    let (mut tx, till) = begin_queue(pool, &reader).await?;
    super::organization_product::require_product_for_read(&mut tx, Product::Transit).await?;
    let rows: Vec<(Uuid, String)> = tx
        .fetch_all(
            sqlx::query_as(
                concat!("SELECT h.sale_id, json_build_object( \
                   'possible_maker_user_ids', CASE WHEN h.status = 'held' THEN \
                     to_json(", possible_makers!(), ") ELSE '[]'::json END, \
                   'maker_user_id', CASE WHEN h.status = 'held' THEN ", presumed_maker!(), " END, \
                   'till_session_id', h.till_session_ref, \
                   'sale_id', h.sale_id, 'trip_id', h.trip_id, 'status', h.status, \
                   'reasons', h.reasons, 'provisional_reference', h.provisional_ref, \
                   'made_at_ms', (extract(epoch FROM h.made_at) * 1000)::bigint, \
                   'held_at', to_char(h.held_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'), \
                   'synced_by_user_id', h.synced_by_user_id, 'till_id', h.till_id, \
                   'currency', h.currency, 'payable_minor', h.payable_minor, \
                   'cash_received_minor', h.cash_received_minor, 'change_minor', h.change_minor, \
                   'tickets', h.tickets, 'resolved_by_user_id', h.resolved_by_user_id, \
                   'resolved_at', to_char(h.resolved_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'), \
                   'reject_reason', h.reject_reason)::text \
                 FROM retail.transit_held_ticket_sales h \
                 WHERE ($1::text IS NULL OR h.status = $1) \
                   AND ($2::uuid IS NULL OR h.sale_id < $2) \
                   AND ($4::uuid IS NULL OR h.till_id = $4) \
                 ORDER BY h.sale_id DESC LIMIT $3"),
            )
            .bind(status)
            .bind(after)
            .bind(i64::from(limit) + 1)
            .bind(till),
        )
        .await?;
    tx.finish().await?;
    let more = rows.len() > usize::from(limit);
    let mut held = Vec::with_capacity(rows.len());
    let mut last = None;
    for (id, text) in rows.into_iter().take(usize::from(limit)) {
        held.push(
            serde_json::from_str(&text)
                .map_err(|e| CommandError::Database(sqlx::Error::Decode(Box::new(e))))?,
        );
        last = Some(id);
    }
    Ok(HeldPage {
        held,
        next_cursor: if more { last } else { None },
    })
}
