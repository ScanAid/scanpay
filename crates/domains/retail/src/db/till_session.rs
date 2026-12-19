//! Till sessions (04 §8.4; POS-01): opened with a float by a cashier at an
//! enrolled terminal, counted and closed. POS commands, through
//! `CommandTx::run_pos`, so the cashier session and device are checked
//! inside each transaction.

use scanpay_tx::{
    Audit, Cashier, Command, CommandError, CommandTx, Completed, Decision, Fingerprint, ReadTx,
    domain::Retail,
};
use scanpay_types::{IdempotencyKey, Money, new_id};
use serde::Serialize;
use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;

use crate::domain::till_session::TillSessionState;

/// DEC-31: Owner, Manager and Cashier operate tills.
const OPERATE: &str = "till.operate";

/// Expected cash (04 §8.4; V29): the float and cash received in, change out.
/// `$1` is the till session.
const EXPECTED_CASH: &str = "SELECT coalesce(sum(CASE WHEN kind = 'change_out' \
                                                  THEN -amount_minor \
                                                  ELSE amount_minor END), 0)::bigint \
                             FROM retail.cash_movements WHERE till_session_id = $1";

fn canonical(id: Uuid, amount: Money) -> Vec<u8> {
    format!("{id}\n{}\n{}", amount.currency(), amount.amount_minor()).into_bytes()
}

/// `open_till_session` (04 §8.4): permission `till.operate`. Only the
/// device's own till, and only while it is active (`till_not_found`, also
/// for another organization's till); one live session per till
/// (`session_already_open`). The float is recorded as the session's first
/// cash movement.
pub async fn open_till_session(
    pool: &PgPool,
    cashier: &Cashier,
    key: IdempotencyKey,
    correlation_id: &str,
    till_id: Uuid,
    float: Money,
) -> Result<Completed, CommandError> {
    let command = Command::new(
        "open_till_session",
        key,
        Fingerprint::new(1, &canonical(till_id, float)),
        correlation_id,
    );
    let (device_till, device_id, cashier_session, user_id) = (
        cashier.till_id(),
        cashier.device_id(),
        cashier.cashier_session_id(),
        cashier.user_id(),
    );
    CommandTx::run_pos(
        pool,
        cashier,
        OPERATE,
        command,
        |tx: &mut CommandTx<Retail>| {
            Box::pin(async move {
                if till_id != device_till {
                    return Ok(Decision::Refuse {
                        code: "till_not_found",
                    });
                }
                let active: bool = tx
                    .fetch_scalar(
                        sqlx::query_scalar(
                            "SELECT EXISTS (SELECT 1 FROM retail.tills \
                         WHERE id = $1 AND status = 'active')",
                        )
                        .bind(till_id),
                    )
                    .await?;
                if !active {
                    return Ok(Decision::Refuse {
                        code: "till_not_found",
                    });
                }
                let id = new_id();
                let opened: Option<(String,)> = tx
                    .fetch_optional(
                        sqlx::query_as(
                            "INSERT INTO retail.till_sessions \
                         (id, organization_id, till_id, device_ref, cashier_session_ref, \
                          opened_by_user_id, currency, float_minor, state, opened_at, version) \
                         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, 'open', clock_timestamp(), 1) \
                         ON CONFLICT (organization_id, till_id) \
                             WHERE state IN ('open', 'counting') DO NOTHING \
                         RETURNING to_char(opened_at AT TIME ZONE 'UTC', \
                                           'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"')",
                        )
                        .bind(id)
                        .bind(tx.organization_id().as_uuid())
                        .bind(till_id)
                        .bind(device_id)
                        .bind(cashier_session)
                        .bind(user_id)
                        .bind(float.currency().as_str())
                        .bind(float.amount_minor()),
                    )
                    .await?;
                let Some((opened_at,)) = opened else {
                    return Ok(Decision::Refuse {
                        code: "session_already_open",
                    });
                };
                if float.is_positive() {
                    tx.execute(
                        sqlx::query(
                            "INSERT INTO retail.cash_movements \
                         (id, organization_id, till_session_id, kind, amount_minor, source_ref, \
                          occurred_at) \
                         VALUES ($1, $2, $3, 'float_in', $4, $3, clock_timestamp())",
                        )
                        .bind(new_id())
                        .bind(tx.organization_id().as_uuid())
                        .bind(id)
                        .bind(float.amount_minor()),
                    )
                    .await?;
                }
                Ok(Decision::Commit {
                    result: json!({
                        "till_session_id": id,
                        "till_id": till_id,
                        "state": "open",
                        "currency": float.currency().as_str(),
                        "float_minor": float.amount_minor(),
                        "opened_at": opened_at,
                    }),
                    audit: Audit::new("open_till_session", "till_session", id),
                    events: vec![],
                })
            })
        },
    )
    .await
}

/// `close_till_session` (04 §8.4): permission `till.operate`, and the
/// caller opened the session or holds `till.manage` (R-10's takeover,
/// decided 18 Dec 2026; else `not_permitted`). Locks the session, records
/// the count, and computes expected cash from the cash movements under the
/// same lock. No variance closes it; any variance holds it in `counting`
/// (DEC-37's safe default), and a later count may close it. Stored
/// refusals: `till_session_not_found` (also for another till's or
/// organization's), `session_closed`, `currency_mismatch`, and
/// `open_sales_remain` while the session has an open sale (each is tendered
/// or voided first).
pub async fn close_till_session(
    pool: &PgPool,
    cashier: &Cashier,
    key: IdempotencyKey,
    correlation_id: &str,
    till_session_id: Uuid,
    counted: Money,
) -> Result<Completed, CommandError> {
    let command = Command::new(
        "close_till_session",
        key,
        Fingerprint::new(1, &canonical(till_session_id, counted)),
        correlation_id,
    );
    let (device_till, cashier_session, user_id) = (
        cashier.till_id(),
        cashier.cashier_session_id(),
        cashier.user_id(),
    );
    CommandTx::run_pos(
        pool,
        cashier,
        OPERATE,
        command,
        |tx: &mut CommandTx<Retail>| {
            Box::pin(async move {
                let session: Option<(String, Uuid, Uuid, String)> = tx
                    .fetch_optional(
                        sqlx::query_as(
                            "SELECT state, till_id, opened_by_user_id, currency \
                         FROM retail.till_sessions WHERE id = $1 FOR UPDATE",
                        )
                        .bind(till_session_id),
                    )
                    .await?;
                let Some((state, till_id, opener, currency)) = session else {
                    return Ok(Decision::Refuse {
                        code: "till_session_not_found",
                    });
                };
                if till_id != device_till {
                    return Ok(Decision::Refuse {
                        code: "till_session_not_found",
                    });
                }
                let state = TillSessionState::parse(&state)
                    .ok_or_else(|| sqlx::Error::Protocol("unknown till session state".into()))?;
                if state == TillSessionState::Closed {
                    return Ok(Decision::Refuse {
                        code: "session_closed",
                    });
                }
                if currency != counted.currency().as_str() {
                    return Ok(Decision::Refuse {
                        code: "currency_mismatch",
                    });
                }
                if opener != user_id {
                    let manages: bool = tx
                        .fetch_scalar(
                            sqlx::query_scalar(
                                "SELECT EXISTS (SELECT 1 FROM organization.member_permissions_v1 \
                             WHERE user_id = $1 AND permission_code = 'till.manage' \
                               AND membership_status = 'active')",
                            )
                            .bind(user_id),
                        )
                        .await?;
                    if !manages {
                        return Ok(Decision::Refuse {
                            code: "not_permitted",
                        });
                    }
                }

                let open_sales: bool = tx
                    .fetch_scalar(
                        sqlx::query_scalar(
                            "SELECT EXISTS (SELECT 1 FROM retail.pos_sales \
                             WHERE till_session_id = $1 AND state = 'open')",
                        )
                        .bind(till_session_id),
                    )
                    .await?;
                if open_sales {
                    return Ok(Decision::Refuse {
                        code: "open_sales_remain",
                    });
                }

                let expected: i64 = tx
                    .fetch_scalar(sqlx::query_scalar(EXPECTED_CASH).bind(till_session_id))
                    .await?;
                let variance = counted
                    .amount_minor()
                    .checked_sub(expected)
                    .ok_or_else(|| sqlx::Error::Protocol("a variance out of range".into()))?;
                let next = state.after_count(variance).map_err(|_| {
                    sqlx::Error::Protocol("a closed session was checked above".into())
                })?;

                tx.execute(
                    sqlx::query(
                        "INSERT INTO retail.till_session_counts \
                     (id, organization_id, till_session_id, counted_by_user_id, \
                      cashier_session_ref, expected_cash_minor, counted_cash_minor, \
                      variance_minor, counted_at) \
                     VALUES ($1, $2, $3, $4, $5, $6, $7, $8, clock_timestamp())",
                    )
                    .bind(new_id())
                    .bind(tx.organization_id().as_uuid())
                    .bind(till_session_id)
                    .bind(user_id)
                    .bind(cashier_session)
                    .bind(expected)
                    .bind(counted.amount_minor())
                    .bind(variance),
                )
                .await?;
                match next {
                    TillSessionState::Closed => {
                        tx.execute(
                            sqlx::query(
                                "UPDATE retail.till_sessions SET state = 'closed', \
                             expected_cash_minor = $2, counted_cash_minor = $3, \
                             variance_minor = 0, closed_at = clock_timestamp(), \
                             closed_by_user_id = $4, version = version + 1 WHERE id = $1",
                            )
                            .bind(till_session_id)
                            .bind(expected)
                            .bind(counted.amount_minor())
                            .bind(user_id),
                        )
                        .await?;
                    }
                    TillSessionState::Counting if state == TillSessionState::Open => {
                        tx.execute(
                            sqlx::query(
                                "UPDATE retail.till_sessions SET state = 'counting', \
                             version = version + 1 WHERE id = $1",
                            )
                            .bind(till_session_id),
                        )
                        .await?;
                    }
                    TillSessionState::Counting | TillSessionState::Open => {}
                }
                let action = if next == TillSessionState::Closed {
                    "close_till_session"
                } else {
                    "count_till_session"
                };
                Ok(Decision::Commit {
                    result: json!({
                        "till_session_id": till_session_id,
                        "state": next.as_str(),
                        "currency": counted.currency().as_str(),
                        "expected_cash_minor": expected,
                        "counted_cash_minor": counted.amount_minor(),
                        "variance_minor": variance,
                    }),
                    audit: Audit::new(action, "till_session", till_session_id),
                    events: vec![],
                })
            })
        },
    )
    .await
}

/// The live session of a device's till, as the API shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, sqlx::FromRow)]
pub struct TillSession {
    pub till_session_id: Uuid,
    pub till_id: Uuid,
    pub state: String,
    pub currency: String,
    pub float_minor: i64,
    pub expected_cash_minor: i64,
    pub opened_by_user_id: Uuid,
    pub opened_at: String,
}

/// The live (open or counting) session of the cashier's till, if any
/// (permission `till.operate`, checked as for a POS command).
pub async fn current_till_session(
    pool: &PgPool,
    cashier: &Cashier,
) -> Result<Option<TillSession>, CommandError> {
    let mut tx = ReadTx::<Retail>::begin_pos(pool, cashier, Some(OPERATE)).await?;
    let session = tx
        .fetch_optional(
            sqlx::query_as(
                "SELECT s.id AS till_session_id, s.till_id, s.state, s.currency::text AS currency, \
                        s.float_minor, \
                        (SELECT coalesce(sum(CASE WHEN m.kind = 'change_out' \
                                                  THEN -m.amount_minor \
                                                  ELSE m.amount_minor END), 0)::bigint \
                         FROM retail.cash_movements m WHERE m.till_session_id = s.id) \
                            AS expected_cash_minor, \
                        s.opened_by_user_id, \
                        to_char(s.opened_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"') \
                            AS opened_at \
                 FROM retail.till_sessions s \
                 WHERE s.till_id = $1 AND s.state IN ('open', 'counting')",
            )
            .bind(cashier.till_id()),
        )
        .await?;
    tx.finish().await?;
    Ok(session)
}
