//! Transit fares (04 §8.4; V2, decided by Mwapsam 27 Dec 2026). A fare is the
//! price of a journey forward along one route, from an origin stop to a later
//! destination stop. Each change is a new row with a start time, now or
//! later; the fare in force for a pair is the latest row that has started
//! and isn't cancelled, a later-created row winning a tie. A fare that hasn't
//! started may be cancelled, once. Owner and Manager set and cancel fares
//! (`transit.manage`); every active member reads them, and so does a till's
//! cashier token. Every command and read first checks the organization runs
//! Transit (POS-26).

use scanpay_tx::{
    Audit, Command, CommandError, CommandTx, Completed, Decision, Fingerprint, ReadTx, SignedIn,
    domain::Retail,
};
use scanpay_types::{Currency, IdempotencyKey, Product, new_id};
use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

use super::SaleReader;
use super::organization_product::{require_product, require_product_for_read};
use crate::domain::transit::{FareAmount, Leg};

const MANAGE: &str = "transit.manage";

/// One fare `f` as the API shows it. `status` is `cancelled`, `scheduled`
/// (not started), `in_force`, or `superseded` (started, with a later-started
/// fare for the same pair in force).
macro_rules! fare_json {
    () => {
        "SELECT json_build_object( \
           'fare_id', f.id, \
           'route_id', f.route_id, \
           'origin', f.origin, \
           'destination', f.destination, \
           'amount_minor', f.amount_minor, \
           'currency', f.currency, \
           'effective_from', to_char(f.effective_from AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'), \
           'created_at', to_char(f.created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'), \
           'cancelled_at', to_char(f.cancelled_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'), \
           'status', CASE \
             WHEN f.cancelled_at IS NOT NULL THEN 'cancelled' \
             WHEN f.effective_from > clock_timestamp() THEN 'scheduled' \
             WHEN EXISTS (SELECT 1 FROM retail.transit_fares n \
                           WHERE n.organization_id = f.organization_id \
                             AND n.route_id = f.route_id AND n.origin = f.origin \
                             AND n.destination = f.destination AND n.cancelled_at IS NULL \
                             AND n.effective_from <= clock_timestamp() \
                             AND (n.effective_from, n.created_at, n.id) \
                                 > (f.effective_from, f.created_at, f.id)) THEN 'superseded' \
             ELSE 'in_force' END \
         )::text FROM retail.transit_fares f"
    };
}

fn parse(text: &str) -> Result<Value, sqlx::Error> {
    serde_json::from_str(text).map_err(|e| sqlx::Error::Decode(Box::new(e)))
}

fn refuse(code: &'static str) -> Result<Decision, sqlx::Error> {
    Ok(Decision::Refuse { code })
}

async fn shown(tx: &mut CommandTx<Retail>, fare: Uuid) -> Result<Value, sqlx::Error> {
    let text: String = tx
        .fetch_scalar(sqlx::query_scalar(concat!(fare_json!(), " WHERE f.id = $1")).bind(fare))
        .await?;
    parse(&text)
}

/// `set_transit_fare`: permission `transit.manage`. A new fare for the leg
/// on the route, starting at `effective_from` (a whole UTC instant, already
/// checked by the caller) or now. Refusals `product_not_enabled`,
/// `route_not_found`, `route_retired`, `stop_not_on_route` and
/// `effective_from_in_past` are stored. Audited. No event: nothing consumes
/// one yet.
#[allow(clippy::too_many_arguments)]
pub async fn set_transit_fare(
    pool: &PgPool,
    signed_in: &SignedIn,
    key: IdempotencyKey,
    correlation_id: &str,
    route_id: Uuid,
    leg: Leg,
    amount: FareAmount,
    currency: Currency,
    effective_from: Option<&str>,
) -> Result<Completed, CommandError> {
    let canonical = format!(
        "{route_id}|{}|{}|{}|{}|{}",
        leg.origin(),
        leg.destination(),
        amount.minor(),
        currency.as_str(),
        effective_from.unwrap_or("")
    );
    let command = Command::new(
        "set_transit_fare",
        key,
        Fingerprint::new(1, canonical.as_bytes()),
        correlation_id,
    );
    let creator = signed_in.user_id();
    let effective_from = effective_from.map(str::to_owned);
    CommandTx::run_member(
        pool,
        signed_in,
        MANAGE,
        command,
        |tx: &mut CommandTx<Retail>| {
            let effective_from = effective_from.clone();
            Box::pin(async move {
                if let Some(refusal) = require_product(tx, Product::Transit).await? {
                    return Ok(refusal);
                }
                // Shared with a retirement's FOR UPDATE: a route can't be
                // retired while a fare is being set on it.
                let route = tx
                    .fetch_optional(
                        sqlx::query_as::<_, (String, i16)>(
                            "SELECT status, stop_count FROM retail.transit_routes \
                             WHERE id = $1 FOR SHARE",
                        )
                        .bind(route_id),
                    )
                    .await?;
                let Some((status, stops)) = route else {
                    return refuse("route_not_found");
                };
                if status == "retired" {
                    return refuse("route_retired");
                }
                if leg.destination() > stops {
                    return refuse("stop_not_on_route");
                }
                let past: bool = tx
                    .fetch_scalar(
                        sqlx::query_scalar(
                            "SELECT $1::text IS NOT NULL \
                             AND $1::text::timestamptz < clock_timestamp()",
                        )
                        .bind(&effective_from),
                    )
                    .await?;
                if past {
                    return refuse("effective_from_in_past");
                }
                let id = new_id();
                tx.execute(
                    sqlx::query(
                        "INSERT INTO retail.transit_fares \
                         (id, organization_id, route_id, origin, destination, amount_minor, \
                          currency, effective_from, created_by_user_id, created_at) \
                         SELECT $1, $2, $3, $4, $5, $6, $7, \
                                coalesce($8::text::timestamptz, t.at), $9, t.at \
                         FROM (SELECT clock_timestamp() AS at) AS t",
                    )
                    .bind(id)
                    .bind(tx.organization_id().as_uuid())
                    .bind(route_id)
                    .bind(leg.origin())
                    .bind(leg.destination())
                    .bind(amount.minor())
                    .bind(currency.as_str())
                    .bind(&effective_from)
                    .bind(creator),
                )
                .await?;
                Ok(Decision::Commit {
                    result: shown(tx, id).await?,
                    audit: Audit::new("set_transit_fare", "transit_fare", id),
                    events: vec![],
                })
            })
        },
    )
    .await
}

/// `cancel_transit_fare`: permission `transit.manage`. Only a fare that
/// hasn't started, once. Refusals `product_not_enabled`, `fare_not_found`,
/// `fare_cancelled` and `fare_already_started` are stored. Audited.
pub async fn cancel_transit_fare(
    pool: &PgPool,
    signed_in: &SignedIn,
    key: IdempotencyKey,
    correlation_id: &str,
    fare_id: Uuid,
) -> Result<Completed, CommandError> {
    let command = Command::new(
        "cancel_transit_fare",
        key,
        Fingerprint::new(1, fare_id.to_string().as_bytes()),
        correlation_id,
    );
    let canceller = signed_in.user_id();
    CommandTx::run_member(
        pool,
        signed_in,
        MANAGE,
        command,
        |tx: &mut CommandTx<Retail>| {
            Box::pin(async move {
                if let Some(refusal) = require_product(tx, Product::Transit).await? {
                    return Ok(refusal);
                }
                let row = tx
                    .fetch_optional(
                        sqlx::query_as::<_, (bool, bool)>(
                            "SELECT cancelled_at IS NOT NULL, \
                                    effective_from <= clock_timestamp() \
                             FROM retail.transit_fares WHERE id = $1 FOR UPDATE",
                        )
                        .bind(fare_id),
                    )
                    .await?;
                let Some((cancelled, started)) = row else {
                    return refuse("fare_not_found");
                };
                if cancelled {
                    return refuse("fare_cancelled");
                }
                if started {
                    return refuse("fare_already_started");
                }
                tx.execute(
                    sqlx::query(
                        "UPDATE retail.transit_fares \
                         SET cancelled_at = clock_timestamp(), cancelled_by_user_id = $2 \
                         WHERE id = $1",
                    )
                    .bind(fare_id)
                    .bind(canceller),
                )
                .await?;
                Ok(Decision::Commit {
                    result: shown(tx, fare_id).await?,
                    audit: Audit::new("cancel_transit_fare", "transit_fare", fare_id),
                    events: vec![],
                })
            })
        },
    )
    .await
}

/// A route's fares in force now and those scheduled, by origin, destination
/// and start: for any active member, or a till's cashier token (to sell
/// tickets). Cancelled and superseded fares are left out. At most 50 stops
/// make at most 1,225 pairs, so the list is bounded without paging. Refused
/// `product_not_enabled` outside Transit and `route_not_found` for a route
/// the organization doesn't have.
pub async fn list_transit_fares(
    pool: &PgPool,
    reader: SaleReader<'_>,
    route_id: Uuid,
) -> Result<Vec<Value>, CommandError> {
    let mut tx = match reader {
        SaleReader::Member(signed_in) => {
            ReadTx::<Retail>::begin_member(pool, signed_in, None).await?
        }
        SaleReader::Terminal(cashier) => ReadTx::<Retail>::begin_pos(pool, cashier, None).await?,
    };
    require_product_for_read(&mut tx, Product::Transit).await?;
    let found: bool = tx
        .fetch_scalar(
            sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM retail.transit_routes WHERE id = $1)")
                .bind(route_id),
        )
        .await?;
    if !found {
        tx.finish().await?;
        return Err(CommandError::Refused("route_not_found"));
    }
    let rows: Vec<(String,)> = tx
        .fetch_all(
            sqlx::query_as(concat!(
                fare_json!(),
                " WHERE f.route_id = $1 AND f.cancelled_at IS NULL \
                 ORDER BY f.origin, f.destination, f.effective_from, f.created_at, f.id"
            ))
            .bind(route_id),
        )
        .await?;
    tx.finish().await?;
    let mut fares = Vec::with_capacity(rows.len());
    for (text,) in &rows {
        let fare = parse(text).map_err(CommandError::Database)?;
        if matches!(fare["status"].as_str(), Some("in_force" | "scheduled")) {
            fares.push(fare);
        }
    }
    Ok(fares)
}
