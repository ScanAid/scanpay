//! Transit routes (04 §8.4; V2, decided by Mwapsam 27 Dec 2026: a module
//! inside `retail`). A route is the organization's, sold at any branch's
//! till, with 2 to 50 ordered stops fixed when it is created. Owner and
//! Manager create, rename and retire routes (`transit.manage`); every active
//! member reads them, and so does a till's cashier token. Every command and
//! read first checks the organization runs Transit (POS-26). Retiring is
//! final, and an active route's name is unique in the organization,
//! ignoring case.

use scanpay_tx::{
    Audit, Command, CommandError, CommandTx, Completed, Decision, Fingerprint, ReadTx, SignedIn,
    domain::Retail,
};
use scanpay_types::{IdempotencyKey, Product, new_id};
use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

use super::SaleReader;
use super::organization_product::{require_product, require_product_for_read};
use crate::domain::transit::{RouteName, RouteStops};

const MANAGE: &str = "transit.manage";

/// The most routes one read returns. An operator has tens of routes; cursor
/// pagination comes if one ever nears this (Proposed, 05 §2).
const LIST_LIMIT: i64 = 500;

/// One route `r` as the API shows it, with its stops in order.
macro_rules! route_json {
    () => {
        "SELECT json_build_object( \
           'route_id', r.id, \
           'name', r.name, \
           'status', r.status, \
           'version', r.version, \
           'created_at', to_char(r.created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'), \
           'retired_at', to_char(r.retired_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'), \
           'stops', (SELECT json_agg(json_build_object('position', s.position, 'name', s.name) \
                                     ORDER BY s.position) \
                       FROM retail.transit_route_stops s \
                      WHERE s.organization_id = r.organization_id AND s.route_id = r.id) \
         )::text FROM retail.transit_routes r"
    };
}

fn parse(text: &str) -> Result<Value, sqlx::Error> {
    serde_json::from_str(text).map_err(|e| sqlx::Error::Decode(Box::new(e)))
}

fn refuse(code: &'static str) -> Result<Decision, sqlx::Error> {
    Ok(Decision::Refuse { code })
}

/// Route names are compared and changed one command at a time in an
/// organization, so a create racing a rename to the same name can't both
/// pass the check.
async fn lock_names(tx: &mut CommandTx<Retail>) -> Result<(), sqlx::Error> {
    let organization = tx.organization_id().as_uuid();
    tx.execute(
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(format!("transit_routes:{organization}")),
    )
    .await?;
    Ok(())
}

async fn name_taken(
    tx: &mut CommandTx<Retail>,
    name: &RouteName,
    except: Option<Uuid>,
) -> Result<bool, sqlx::Error> {
    tx.fetch_scalar(
        sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM retail.transit_routes \
             WHERE status = 'active' AND lower(name) = lower($1) \
               AND ($2::uuid IS NULL OR id <> $2))",
        )
        // Lowered by PostgreSQL on both sides, as the unique index does:
        // Rust's lowering differs for some text (a Greek final sigma).
        .bind(name.as_str())
        .bind(except),
    )
    .await
}

async fn shown(tx: &mut CommandTx<Retail>, route: Uuid) -> Result<Value, sqlx::Error> {
    let text: String = tx
        .fetch_scalar(sqlx::query_scalar(concat!(route_json!(), " WHERE r.id = $1")).bind(route))
        .await?;
    parse(&text)
}

/// `create_transit_route`: permission `transit.manage`. Writes the route and
/// its stops, in order, in one transaction. Refusals `product_not_enabled`,
/// `route_name_taken` and `stops_duplicate` (repeated in PostgreSQL's
/// lowering) are stored. Audited. No event: nothing consumes one yet.
pub async fn create_transit_route(
    pool: &PgPool,
    signed_in: &SignedIn,
    key: IdempotencyKey,
    correlation_id: &str,
    name: &RouteName,
    stops: &RouteStops,
) -> Result<Completed, CommandError> {
    let canonical = format!("{}|{}", name.as_str(), stops.names().join("\u{1f}"));
    let command = Command::new(
        "create_transit_route",
        key,
        Fingerprint::new(1, canonical.as_bytes()),
        correlation_id,
    );
    let creator = signed_in.user_id();
    CommandTx::run_member(
        pool,
        signed_in,
        MANAGE,
        command,
        |tx: &mut CommandTx<Retail>| {
            let name = name.clone();
            let stops = stops.names().to_vec();
            Box::pin(async move {
                if let Some(refusal) = require_product(tx, Product::Transit).await? {
                    return Ok(refusal);
                }
                let repeated: bool = tx
                    .fetch_scalar(
                        sqlx::query_scalar(
                            "SELECT count(DISTINCT lower(x)) <> cardinality($1::text[]) \
                             FROM unnest($1::text[]) AS x",
                        )
                        .bind(&stops),
                    )
                    .await?;
                if repeated {
                    return refuse("stops_duplicate");
                }
                lock_names(tx).await?;
                if name_taken(tx, &name, None).await? {
                    return refuse("route_name_taken");
                }
                let id = new_id();
                let organization = tx.organization_id().as_uuid();
                let count = i16::try_from(stops.len())
                    .map_err(|_| sqlx::Error::Protocol("a route has at most 50 stops".into()))?;
                tx.execute(
                    sqlx::query(
                        "INSERT INTO retail.transit_routes \
                         (id, organization_id, name, stop_count, status, version, \
                          created_by_user_id, created_at) \
                         VALUES ($1, $2, $3, $4, 'active', 1, $5, clock_timestamp())",
                    )
                    .bind(id)
                    .bind(organization)
                    .bind(name.as_str())
                    .bind(count)
                    .bind(creator),
                )
                .await?;
                tx.execute(
                    sqlx::query(
                        "INSERT INTO retail.transit_route_stops \
                         (organization_id, route_id, position, name) \
                         SELECT $1, $2, x.position, x.name \
                         FROM unnest($3::text[]) WITH ORDINALITY AS x(name, position)",
                    )
                    .bind(organization)
                    .bind(id)
                    .bind(&stops),
                )
                .await?;
                Ok(Decision::Commit {
                    result: shown(tx, id).await?,
                    audit: Audit::new("create_transit_route", "transit_route", id),
                    events: vec![],
                })
            })
        },
    )
    .await
}

/// Locks the route's row and checks it may change: it exists, is active and
/// is at `version`. `Err` is the refusal code to store.
async fn lock_for_change(
    tx: &mut CommandTx<Retail>,
    route: Uuid,
    version: i32,
) -> Result<Result<(), &'static str>, sqlx::Error> {
    let row = tx
        .fetch_optional(
            sqlx::query_as::<_, (String, i32)>(
                "SELECT status, version FROM retail.transit_routes WHERE id = $1 FOR UPDATE",
            )
            .bind(route),
        )
        .await?;
    let Some((status, current)) = row else {
        return Ok(Err("route_not_found"));
    };
    if status == "retired" {
        return Ok(Err("route_retired"));
    }
    if current != version {
        return Ok(Err("version_conflict"));
    }
    Ok(Ok(()))
}

/// `rename_transit_route`: permission `transit.manage`. Needs the route's
/// current `version`; its stops never change. Refusals
/// `product_not_enabled`, `route_not_found`, `route_retired`,
/// `version_conflict` and `route_name_taken` are stored. Audited.
pub async fn rename_transit_route(
    pool: &PgPool,
    signed_in: &SignedIn,
    key: IdempotencyKey,
    correlation_id: &str,
    route_id: Uuid,
    version: i32,
    name: &RouteName,
) -> Result<Completed, CommandError> {
    let canonical = format!("{route_id}|{version}|{}", name.as_str());
    let command = Command::new(
        "rename_transit_route",
        key,
        Fingerprint::new(1, canonical.as_bytes()),
        correlation_id,
    );
    CommandTx::run_member(
        pool,
        signed_in,
        MANAGE,
        command,
        |tx: &mut CommandTx<Retail>| {
            let name = name.clone();
            Box::pin(async move {
                if let Some(refusal) = require_product(tx, Product::Transit).await? {
                    return Ok(refusal);
                }
                // The name lock first, then the row, as create takes them.
                lock_names(tx).await?;
                if let Err(code) = lock_for_change(tx, route_id, version).await? {
                    return refuse(code);
                }
                if name_taken(tx, &name, Some(route_id)).await? {
                    return refuse("route_name_taken");
                }
                tx.execute(
                    sqlx::query(
                        "UPDATE retail.transit_routes SET name = $2, version = version + 1 \
                         WHERE id = $1",
                    )
                    .bind(route_id)
                    .bind(name.as_str()),
                )
                .await?;
                Ok(Decision::Commit {
                    result: shown(tx, route_id).await?,
                    audit: Audit::new("rename_transit_route", "transit_route", route_id),
                    events: vec![],
                })
            })
        },
    )
    .await
}

/// `retire_transit_route`: permission `transit.manage`. Final: a retired
/// route is never renamed or sold again, and its name is free. Needs the
/// route's current `version`. Refusals `product_not_enabled`,
/// `route_not_found`, `route_retired`, `version_conflict` and
/// `route_has_scheduled_trips` (scheduled trips remain) are stored.
/// Audited.
pub async fn retire_transit_route(
    pool: &PgPool,
    signed_in: &SignedIn,
    key: IdempotencyKey,
    correlation_id: &str,
    route_id: Uuid,
    version: i32,
) -> Result<Completed, CommandError> {
    let canonical = format!("{route_id}|{version}");
    let command = Command::new(
        "retire_transit_route",
        key,
        Fingerprint::new(1, canonical.as_bytes()),
        correlation_id,
    );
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
                if let Err(code) = lock_for_change(tx, route_id, version).await? {
                    return refuse(code);
                }
                // The route's row is locked, and scheduling a trip takes it
                // FOR SHARE, so no trip can be scheduled behind this check.
                let has_trips: bool = tx
                    .fetch_scalar(
                        sqlx::query_scalar(
                            "SELECT EXISTS (SELECT 1 FROM retail.transit_trips \
                             WHERE route_id = $1 AND status = 'scheduled')",
                        )
                        .bind(route_id),
                    )
                    .await?;
                if has_trips {
                    return refuse("route_has_scheduled_trips");
                }
                tx.execute(
                    sqlx::query(
                        "UPDATE retail.transit_routes \
                         SET status = 'retired', retired_at = clock_timestamp(), \
                             version = version + 1 \
                         WHERE id = $1",
                    )
                    .bind(route_id),
                )
                .await?;
                Ok(Decision::Commit {
                    result: shown(tx, route_id).await?,
                    audit: Audit::new("retire_transit_route", "transit_route", route_id),
                    events: vec![],
                })
            })
        },
    )
    .await
}

/// The session organization's routes by name, with their stops: for any
/// active member, or a till's cashier token (to sell tickets). Retired
/// routes are left out unless `include_retired`. Bounded at 500 rows and
/// unpaged (Proposed, 05 §2). Refused `product_not_enabled` outside Transit.
pub async fn list_transit_routes(
    pool: &PgPool,
    reader: SaleReader<'_>,
    include_retired: bool,
) -> Result<Vec<Value>, CommandError> {
    let mut tx = match reader {
        SaleReader::Member(signed_in) => {
            ReadTx::<Retail>::begin_member(pool, signed_in, None).await?
        }
        SaleReader::Terminal(cashier) => ReadTx::<Retail>::begin_pos(pool, cashier, None).await?,
    };
    require_product_for_read(&mut tx, Product::Transit).await?;
    let rows: Vec<(String,)> = tx
        .fetch_all(
            sqlx::query_as(concat!(
                route_json!(),
                " WHERE ($1 OR r.status = 'active') ORDER BY lower(r.name), r.id LIMIT $2"
            ))
            .bind(include_retired)
            .bind(LIST_LIMIT),
        )
        .await?;
    tx.finish().await?;
    rows.iter()
        .map(|(text,)| parse(text).map_err(CommandError::Database))
        .collect()
}
