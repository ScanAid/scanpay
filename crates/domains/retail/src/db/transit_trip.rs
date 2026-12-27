//! Transit trips (04 §8.4; V2, decided by Mwapsam 27 Dec 2026). A trip is one
//! scheduled departure of a route, with a seat count that bounds its valid
//! tickets (`db::transit_ticket`). Owner and Manager schedule and cancel
//! trips (`transit.manage`); anyone holding `till.manage`, at a till or from
//! the workspace, marks one departed, which stops sales. Departing and
//! cancelling are final, and nothing departs by the clock. Every active
//! member reads trips, and so does a till's cashier token. Every command and
//! read first checks the organization runs Transit (POS-26).

use scanpay_tx::{
    Audit, Cashier, Command, CommandError, CommandTx, Completed, Decision, Fingerprint,
    HandlerFuture, ReadTx, SignedIn, domain::Retail,
};
use scanpay_types::{IdempotencyKey, Product, new_id};
use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

use super::SaleReader;
use super::organization_product::{require_product, require_product_for_read};
use crate::domain::transit::Seats;

const MANAGE: &str = "transit.manage";
/// Marking a trip departed: Owner and Manager, at a till or not.
const DEPART: &str = "till.manage";

/// One trip `t` with its route `r` as the API shows it (an expression).
macro_rules! trip_object {
    () => {
        "json_build_object( \
           'trip_id', t.id, \
           'route_id', t.route_id, \
           'route_name', r.name, \
           'departs_at', to_char(t.departs_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'), \
           'seats', t.seats, \
           'numbered_seats', t.numbered_seats, \
           'status', t.status, \
           'version', t.version, \
           'created_at', to_char(t.created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'), \
           'departed_at', to_char(t.departed_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'), \
           'cancelled_at', to_char(t.cancelled_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'), \
           'cancel_reason', t.cancel_reason \
         )::text"
    };
}

/// The trips `t` with their routes `r`.
macro_rules! trip_from {
    () => {
        " FROM retail.transit_trips t \
         JOIN retail.transit_routes r \
           ON r.organization_id = t.organization_id AND r.id = t.route_id"
    };
}

fn parse(text: &str) -> Result<Value, sqlx::Error> {
    serde_json::from_str(text).map_err(|e| sqlx::Error::Decode(Box::new(e)))
}

fn refuse(code: &'static str) -> Result<Decision, sqlx::Error> {
    Ok(Decision::Refuse { code })
}

async fn shown(tx: &mut CommandTx<Retail>, trip: Uuid) -> Result<Value, sqlx::Error> {
    let text: String = tx
        .fetch_scalar(
            sqlx::query_scalar(concat!(
                "SELECT ",
                trip_object!(),
                trip_from!(),
                " WHERE t.id = $1"
            ))
            .bind(trip),
        )
        .await?;
    parse(&text)
}

/// `schedule_transit_trip`: permission `transit.manage`. A trip of the route
/// departing at `departs_at` (a whole UTC instant, already checked by the
/// caller) with `seats`, numbered or not (fixed once scheduled). Refusals `product_not_enabled`, `route_not_found`,
/// `route_retired`, `departs_at_in_past` and `trip_exists` (the route has a
/// trip at that time) are stored. Audited. No event: nothing consumes one.
#[allow(clippy::too_many_arguments)]
pub async fn schedule_transit_trip(
    pool: &PgPool,
    signed_in: &SignedIn,
    key: IdempotencyKey,
    correlation_id: &str,
    route_id: Uuid,
    departs_at: &str,
    seats: Seats,
    numbered: bool,
) -> Result<Completed, CommandError> {
    // An unnumbered trip keeps the fingerprint it had before seats could be
    // numbered.
    let canonical = format!(
        "{route_id}|{departs_at}|{}{}",
        seats.count(),
        if numbered { "|numbered" } else { "" }
    );
    let command = Command::new(
        "schedule_transit_trip",
        key,
        Fingerprint::new(1, canonical.as_bytes()),
        correlation_id,
    );
    let creator = signed_in.user_id();
    let departs_at = departs_at.to_owned();
    CommandTx::run_member(
        pool,
        signed_in,
        MANAGE,
        command,
        |tx: &mut CommandTx<Retail>| {
            let departs_at = departs_at.clone();
            Box::pin(async move {
                if let Some(refusal) = require_product(tx, Product::Transit).await? {
                    return Ok(refusal);
                }
                // Shared with a retirement's FOR UPDATE, so a route can't be
                // retired while a trip is being scheduled on it.
                let status = tx
                    .fetch_optional(
                        sqlx::query_as::<_, (String,)>(
                            "SELECT status FROM retail.transit_routes WHERE id = $1 FOR SHARE",
                        )
                        .bind(route_id),
                    )
                    .await?;
                let Some((status,)) = status else {
                    return refuse("route_not_found");
                };
                if status == "retired" {
                    return refuse("route_retired");
                }
                let past: bool = tx
                    .fetch_scalar(
                        sqlx::query_scalar("SELECT $1::text::timestamptz <= clock_timestamp()")
                            .bind(&departs_at),
                    )
                    .await?;
                if past {
                    return refuse("departs_at_in_past");
                }
                // Departures of one route are scheduled one at a time, so
                // two schedules of the same time can't both pass the check.
                tx.execute(
                    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
                        .bind(format!("transit_trips:{route_id}")),
                )
                .await?;
                let taken: bool = tx
                    .fetch_scalar(
                        sqlx::query_scalar(
                            "SELECT EXISTS (SELECT 1 FROM retail.transit_trips \
                             WHERE route_id = $1 AND departs_at = $2::text::timestamptz \
                               AND status <> 'cancelled')",
                        )
                        .bind(route_id)
                        .bind(&departs_at),
                    )
                    .await?;
                if taken {
                    return refuse("trip_exists");
                }
                let id = new_id();
                tx.execute(
                    sqlx::query(
                        "INSERT INTO retail.transit_trips \
                         (id, organization_id, route_id, departs_at, seats, numbered_seats, \
                          status, version, created_by_user_id, created_at) \
                         VALUES ($1, $2, $3, $4::text::timestamptz, $5, $7, 'scheduled', 1, \
                                 $6, clock_timestamp())",
                    )
                    .bind(id)
                    .bind(tx.organization_id().as_uuid())
                    .bind(route_id)
                    .bind(&departs_at)
                    .bind(seats.count())
                    .bind(creator)
                    .bind(numbered),
                )
                .await?;
                Ok(Decision::Commit {
                    result: shown(tx, id).await?,
                    audit: Audit::new("schedule_transit_trip", "transit_trip", id),
                    events: vec![],
                })
            })
        },
    )
    .await
}

/// Locks the trip's row and checks it is scheduled and at `version`. `Err`
/// is the refusal code to store.
async fn lock_scheduled(
    tx: &mut CommandTx<Retail>,
    trip: Uuid,
    version: i32,
) -> Result<Result<(), &'static str>, sqlx::Error> {
    let row = tx
        .fetch_optional(
            sqlx::query_as::<_, (String, i32)>(
                "SELECT status, version FROM retail.transit_trips WHERE id = $1 FOR UPDATE",
            )
            .bind(trip),
        )
        .await?;
    let Some((status, current)) = row else {
        return Ok(Err("trip_not_found"));
    };
    match status.as_str() {
        "departed" => return Ok(Err("trip_departed")),
        "cancelled" => return Ok(Err("trip_cancelled")),
        _ => {}
    }
    if current != version {
        return Ok(Err("version_conflict"));
    }
    Ok(Ok(()))
}

/// Who marks a trip departed: a member from the workspace, or a till.
pub enum TripActor<'a> {
    Member(&'a SignedIn),
    Terminal(&'a Cashier),
}

/// `depart_transit_trip`: permission `till.manage` (Owner, Manager), with a
/// member's token or at a till. Needs the trip's current `version`. Sales
/// stop; unvalidated tickets show as expired. Refusals
/// `product_not_enabled`, `trip_not_found`, `trip_departed`,
/// `trip_cancelled` and `version_conflict` are stored. Audited.
pub async fn depart_transit_trip(
    pool: &PgPool,
    actor: TripActor<'_>,
    key: IdempotencyKey,
    correlation_id: &str,
    trip_id: Uuid,
    version: i32,
) -> Result<Completed, CommandError> {
    let canonical = format!("{trip_id}|{version}");
    let command = Command::new(
        "depart_transit_trip",
        key,
        Fingerprint::new(1, canonical.as_bytes()),
        correlation_id,
    );
    let user = match actor {
        TripActor::Member(signed_in) => signed_in.user_id(),
        TripActor::Terminal(cashier) => cashier.user_id(),
    };
    match actor {
        TripActor::Member(signed_in) => {
            CommandTx::run_member(pool, signed_in, DEPART, command, |tx| {
                depart(tx, trip_id, version, user)
            })
            .await
        }
        TripActor::Terminal(cashier) => {
            CommandTx::run_pos(pool, cashier, DEPART, command, |tx| {
                depart(tx, trip_id, version, user)
            })
            .await
        }
    }
}

fn depart(
    tx: &mut CommandTx<Retail>,
    trip_id: Uuid,
    version: i32,
    user: Uuid,
) -> HandlerFuture<'_> {
    Box::pin(async move {
        if let Some(refusal) = require_product(tx, Product::Transit).await? {
            return Ok(refusal);
        }
        if let Err(code) = lock_scheduled(tx, trip_id, version).await? {
            return refuse(code);
        }
        tx.execute(
            sqlx::query(
                "UPDATE retail.transit_trips \
                 SET status = 'departed', departed_at = clock_timestamp(), \
                     departed_by_user_id = $2, version = version + 1 \
                 WHERE id = $1",
            )
            .bind(trip_id)
            .bind(user),
        )
        .await?;
        Ok(Decision::Commit {
            result: shown(tx, trip_id).await?,
            audit: Audit::new("depart_transit_trip", "transit_trip", trip_id),
            events: vec![],
        })
    })
}

/// `cancel_transit_trip`: permission `transit.manage`. Only a scheduled
/// trip, at its current `version`, with a reason (already checked by the
/// caller), holding no live ticket (pending, valid or validated:
/// `trip_has_tickets`; void the open sales first). Refusals
/// `product_not_enabled`, `trip_not_found`, `trip_departed`,
/// `trip_cancelled`, `version_conflict` and `trip_has_tickets` are stored.
/// Audited.
pub async fn cancel_transit_trip(
    pool: &PgPool,
    signed_in: &SignedIn,
    key: IdempotencyKey,
    correlation_id: &str,
    trip_id: Uuid,
    version: i32,
    reason: &str,
) -> Result<Completed, CommandError> {
    let canonical = format!("{trip_id}|{version}|{reason}");
    let command = Command::new(
        "cancel_transit_trip",
        key,
        Fingerprint::new(1, canonical.as_bytes()),
        correlation_id,
    );
    let canceller = signed_in.user_id();
    let reason = reason.to_owned();
    CommandTx::run_member(
        pool,
        signed_in,
        MANAGE,
        command,
        |tx: &mut CommandTx<Retail>| {
            let reason = reason.clone();
            Box::pin(async move {
                if let Some(refusal) = require_product(tx, Product::Transit).await? {
                    return Ok(refusal);
                }
                if let Err(code) = lock_scheduled(tx, trip_id, version).await? {
                    return refuse(code);
                }
                // The trip lock keeps a ticket from being sold meanwhile.
                let has_tickets: bool = tx
                    .fetch_scalar(
                        sqlx::query_scalar(
                            "SELECT EXISTS (SELECT 1 FROM retail.transit_tickets \
                             WHERE trip_id = $1 AND status IN ('pending', 'valid', 'validated'))",
                        )
                        .bind(trip_id),
                    )
                    .await?;
                if has_tickets {
                    return refuse("trip_has_tickets");
                }
                tx.execute(
                    sqlx::query(
                        "UPDATE retail.transit_trips \
                         SET status = 'cancelled', cancelled_at = clock_timestamp(), \
                             cancelled_by_user_id = $2, cancel_reason = $3, \
                             version = version + 1 \
                         WHERE id = $1",
                    )
                    .bind(trip_id)
                    .bind(canceller)
                    .bind(&reason),
                )
                .await?;
                Ok(Decision::Commit {
                    result: shown(tx, trip_id).await?,
                    audit: Audit::new("cancel_transit_trip", "transit_trip", trip_id),
                    events: vec![],
                })
            })
        },
    )
    .await
}

async fn begin_read(pool: &PgPool, reader: SaleReader<'_>) -> Result<ReadTx<Retail>, CommandError> {
    let mut tx = match reader {
        SaleReader::Member(signed_in) => {
            ReadTx::<Retail>::begin_member(pool, signed_in, None).await?
        }
        SaleReader::Terminal(cashier) => ReadTx::<Retail>::begin_pos(pool, cashier, None).await?,
    };
    require_product_for_read(&mut tx, Product::Transit).await?;
    Ok(tx)
}

/// One trip, for any active member or a till. Refused `product_not_enabled`
/// outside Transit and `trip_not_found` for a trip the organization doesn't
/// have.
pub async fn read_transit_trip(
    pool: &PgPool,
    reader: SaleReader<'_>,
    trip_id: Uuid,
) -> Result<Value, CommandError> {
    let mut tx = begin_read(pool, reader).await?;
    let row: Option<(String,)> = tx
        .fetch_optional(
            sqlx::query_as(concat!(
                "SELECT ",
                trip_object!(),
                trip_from!(),
                " WHERE t.id = $1"
            ))
            .bind(trip_id),
        )
        .await?;
    tx.finish().await?;
    let Some((text,)) = row else {
        return Err(CommandError::Refused("trip_not_found"));
    };
    parse(&text).map_err(CommandError::Database)
}

/// A page of trips by departure time.
#[derive(Debug, serde::Serialize)]
pub struct TripPage {
    pub trips: Vec<Value>,
    /// The last trip's id when more follow; pass it as `after`.
    pub next_cursor: Option<Uuid>,
}

/// Trips in `status`, optionally of one route, by departure time then id,
/// a page at a time: for any active member or a till. The caller bounds
/// `limit`; a cursor the organization doesn't have gives an empty page.
pub async fn list_transit_trips(
    pool: &PgPool,
    reader: SaleReader<'_>,
    status: &str,
    route_id: Option<Uuid>,
    after: Option<Uuid>,
    limit: u16,
) -> Result<TripPage, CommandError> {
    let mut tx = begin_read(pool, reader).await?;
    let mut rows: Vec<(Uuid, String)> = tx
        .fetch_all(
            sqlx::query_as(concat!(
                "SELECT t.id, ",
                trip_object!(),
                trip_from!(),
                " WHERE t.status = $1 \
                   AND ($2::uuid IS NULL OR t.route_id = $2) \
                   AND ($3::uuid IS NULL OR (t.departs_at, t.id) > \
                        (SELECT c.departs_at, c.id FROM retail.transit_trips c WHERE c.id = $3)) \
                 ORDER BY t.departs_at, t.id \
                 LIMIT $4"
            ))
            .bind(status)
            .bind(route_id)
            .bind(after)
            .bind(i64::from(limit) + 1),
        )
        .await?;
    tx.finish().await?;
    let more = rows.len() > usize::from(limit);
    rows.truncate(usize::from(limit));
    let next_cursor = if more {
        rows.last().map(|(id, _)| *id)
    } else {
        None
    };
    let trips = rows
        .iter()
        .map(|(_, text)| parse(text).map_err(CommandError::Database))
        .collect::<Result<_, _>>()?;
    Ok(TripPage { trips, next_cursor })
}
