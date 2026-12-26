//! An organization's sales tax rate (04 §8.4; V23, decided by Mwapsam 25 Dec
//! 2026): setting it, and reading it with its history. A sale takes the rate
//! in force when it is created (see `sale.rs`); this module only keeps the
//! rates.

use scanpay_tx::{
    Audit, Command, CommandError, CommandTx, Completed, Decision, Fingerprint, ReadTx, SignedIn,
    domain::Retail,
};
use scanpay_types::{IdempotencyKey, new_id};
use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

use crate::domain::tax::TaxRate;

/// DEC-31 (V23): the Owner sets the rate.
const MANAGE: &str = "tax.manage";
/// Owner, Manager and Finance read it.
const READ: &str = "tax.read";

/// One rate row as the API shows it; `$` placeholders are the caller's.
macro_rules! rate_json {
    () => {
        "SELECT r.id, json_build_object( \
           'tax_rate_id', r.id, \
           'rate_percent', to_char(r.rate_bp / 100.0, 'FM990.00'), \
           'effective_from', to_char(r.effective_from AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'), \
           'created_at', to_char(r.created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'), \
           'created_by_user_id', r.created_by_user_id \
         )::text FROM retail.tax_rates r"
    };
}

/// `create_tax_rate` (V23): permission `tax.manage`. The rate starts at
/// `effective_from` (a whole UTC instant, already checked by the caller) or
/// now; one in the past is refused `effective_from_in_past` (stored). It is a
/// new row: nothing is edited, and a later row wins a tie. Audited, with its
/// refusals. No event: nothing consumes one.
pub async fn create_tax_rate(
    pool: &PgPool,
    signed_in: &SignedIn,
    key: IdempotencyKey,
    correlation_id: &str,
    rate: TaxRate,
    effective_from: Option<&str>,
) -> Result<Completed, CommandError> {
    let canonical = format!("{}|{}", rate.basis_points(), effective_from.unwrap_or(""));
    let command = Command::new(
        "create_tax_rate",
        key,
        Fingerprint::new(1, canonical.as_bytes()),
        correlation_id,
    )
    .sensitive();
    let creator = signed_in.user_id();
    let basis_points = i16::try_from(rate.basis_points()).unwrap_or(i16::MAX);
    let effective_from = effective_from.map(str::to_owned);
    CommandTx::run_member(
        pool,
        signed_in,
        MANAGE,
        command,
        |tx: &mut CommandTx<Retail>| {
            let effective_from = effective_from.clone();
            Box::pin(async move {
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
                    return Ok(Decision::Refuse {
                        code: "effective_from_in_past",
                    });
                }
                let id = new_id();
                tx.execute(
                    sqlx::query(
                        "INSERT INTO retail.tax_rates \
                         (id, organization_id, rate_bp, effective_from, created_by_user_id, \
                          created_at) \
                         VALUES ($1, $2, $3, coalesce($4::text::timestamptz, clock_timestamp()), \
                                 $5, clock_timestamp())",
                    )
                    .bind(id)
                    .bind(tx.organization_id().as_uuid())
                    .bind(basis_points)
                    .bind(&effective_from)
                    .bind(creator),
                )
                .await?;
                let text: String = tx
                    .fetch_scalar(
                        sqlx::query_scalar(concat!(
                            "SELECT t.json FROM (",
                            rate_json!(),
                            " WHERE r.id = $1) AS t(id, json)"
                        ))
                        .bind(id),
                    )
                    .await?;
                let result: Value =
                    serde_json::from_str(&text).map_err(|e| sqlx::Error::Decode(Box::new(e)))?;
                Ok(Decision::Commit {
                    result,
                    audit: Audit::new("create_tax_rate", "tax_rate", id),
                    events: vec![],
                })
            })
        },
    )
    .await
}

/// A page of rates, newest created first, with the rate in force now.
#[derive(Debug, serde::Serialize)]
pub struct TaxRatePage {
    /// The rate in force now, or `None` when none has started.
    pub current: Option<Value>,
    pub rates: Vec<Value>,
    /// The last rate's id when more follow; pass it as `after`.
    pub next_cursor: Option<Uuid>,
}

/// `list_tax_rates` (V23): permission `tax.read`. The caller bounds `limit`.
pub async fn list_tax_rates(
    pool: &PgPool,
    signed_in: &SignedIn,
    after: Option<Uuid>,
    limit: u16,
) -> Result<TaxRatePage, CommandError> {
    let mut tx = ReadTx::<Retail>::begin_member(pool, signed_in, Some(READ)).await?;
    let current: Option<(Uuid, String)> = tx
        .fetch_optional(sqlx::query_as(concat!(
            rate_json!(),
            " WHERE r.effective_from <= clock_timestamp() \
              ORDER BY r.effective_from DESC, r.created_at DESC, r.id DESC LIMIT 1"
        )))
        .await?;
    let rows: Vec<(Uuid, String)> = tx
        .fetch_all(
            sqlx::query_as(concat!(
                rate_json!(),
                " WHERE ($1::uuid IS NULL OR r.id < $1) ORDER BY r.id DESC LIMIT $2"
            ))
            .bind(after)
            .bind(i64::from(limit) + 1),
        )
        .await?;
    tx.finish().await?;
    let parse = |text: &str| {
        serde_json::from_str::<Value>(text)
            .map_err(|e| CommandError::Database(sqlx::Error::Decode(Box::new(e))))
    };
    let more = rows.len() > usize::from(limit);
    let mut rates = Vec::with_capacity(rows.len());
    let mut last = None;
    for (id, text) in rows.into_iter().take(usize::from(limit)) {
        rates.push(parse(&text)?);
        last = Some(id);
    }
    Ok(TaxRatePage {
        current: current.map(|(_, text)| parse(&text)).transpose()?,
        rates,
        next_cursor: if more { last } else { None },
    })
}
