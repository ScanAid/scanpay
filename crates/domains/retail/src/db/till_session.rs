//! Till sessions (04 §8.4; POS-01): opened with a float by a cashier at an
//! enrolled terminal, counted and closed. POS commands, through
//! `CommandTx::run_pos`, so the cashier session and device are checked
//! inside each transaction.

use scanpay_tx::{
    Audit, Cashier, Command, CommandError, CommandTx, Completed, Decision, Event, Fingerprint,
    ReadTx, SignedIn, SystemCommand, domain::Retail,
};
use scanpay_types::{IdempotencyKey, Money, OrganizationId, new_id};
use serde::Serialize;
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use super::decider::{Decider, disconnected_till};
use super::offline::{own_sales_wait, rejected_in};
use super::restaurant_guest::close_idle;
use crate::domain::till_session::TillSessionState;

/// DEC-31: Owner, Manager and Cashier operate tills.
const OPERATE: &str = "till.operate";

/// Expected cash (04 §8.4; V29; POS-16): the float and cash received in,
/// change and cash refunds out. `$1` is the till session.
pub(super) const EXPECTED_CASH: &str = "SELECT coalesce(sum(CASE WHEN kind IN ('change_out', 'refund_out', 'abandon_out') \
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
                         WHERE id = $1 AND status = 'active' FOR SHARE)",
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
                let opened: Option<(String, Uuid)> = tx
                    .fetch_optional(
                        sqlx::query_as(
                            "INSERT INTO retail.till_sessions \
                         (id, organization_id, till_id, device_ref, cashier_session_ref, \
                          opened_by_user_id, currency, float_minor, state, opened_at, version) \
                         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, 'open', clock_timestamp(), 1) \
                         ON CONFLICT (organization_id, till_id) \
                             WHERE state IN ('open', 'counting') DO NOTHING \
                         RETURNING to_char(opened_at AT TIME ZONE 'UTC', \
                                           'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'), branch_ref",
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
                let Some((opened_at, branch_id)) = opened else {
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
                        "branch_id": branch_id,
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

/// The event stream of one till session's counts: aggregate id the session,
/// version the count's place in it.
const CASH_UP: &str = "till_session_cash_up";

/// `close_till_session` (04 §8.4): permission `till.operate`, and the
/// caller opened the session or holds `till.manage` (R-10's takeover,
/// decided 18 Dec 2026; else `not_permitted`). Locks the session, records
/// the count, and computes expected cash from the cash movements under the
/// same lock. No variance closes it; any variance holds it in `counting`
/// (DEC-37's safe default) and publishes `till_session.variance_held` for
/// workflow's approval; a later count may close it, and so may the
/// approval of the latest count ([`close_approved_variance`]). A later count
/// that matches publishes `till_session.variance_cleared`, so workflow ends
/// the pending request instead of leaving it to be approved for nothing. Until
/// the session closes, the expected cash and the variance are shown only to a
/// caller holding `till.manage` (Mwapsam, 1 Jan 2027). Stored
/// refusals: `till_session_not_found` (also for another till's or
/// organization's), `session_closed`, `currency_mismatch`, and
/// `open_sales_remain` while the session has an open sale (each is tendered
/// or voided first), `open_orders_remain` while it has an open Restaurant
/// order (each is cancelled first), `guest_orders_waiting` while a guest's
/// order from a phone waits for staff (V32, M3; each is confirmed or refused
/// first), `open_bills_remain` while it has an
/// unpaid Restaurant bill (each is paid or voided first) and
/// `open_ticket_sales_remain` while it has an open Transit ticket sale (each
/// is paid or voided first). `held_sales_remain` while it is open and an
/// offline sale of the cashier who opened it still waits for review and could
/// go on it ([`own_sales_wait`]); a session being counted takes no sale, so
/// its recount is never stopped for one.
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
    let closer = Closer {
        till: cashier.till_id(),
        user: cashier.user_id(),
        cashier_session: Some(cashier.cashier_session_id()),
        disconnected: false,
    };
    CommandTx::run_pos(
        pool,
        cashier,
        OPERATE,
        command,
        move |tx: &mut CommandTx<Retail>| {
            Box::pin(count_and_close(tx, closer, till_session_id, counted))
        },
    )
    .await
}

/// `close_disconnected_till` (slice 2c; POS-10; R-10; Mwapsam, 2 Jan 2027): an
/// Owner or Manager (`till.manage`) counts and closes the session of a till
/// whose device was revoked (lost or broken), on their own phone with a
/// step-up (`step_up_required`) or at another till with their PIN. The count is
/// theirs, and in no cashier session. Everything else is as for
/// [`close_till_session`], and what is still open there blocks it the same
/// way: they void or cancel each first. Stored refusals: that command's, and
/// `till_still_connected` while the till has an active device.
pub async fn close_disconnected_till(
    pool: &PgPool,
    decider: impl Into<Decider<'_>>,
    key: IdempotencyKey,
    correlation_id: &str,
    till_session_id: Uuid,
    counted: Money,
) -> Result<Completed, CommandError> {
    let decider = decider.into();
    let mut request = canonical(till_session_id, counted);
    request.extend_from_slice(decider.fingerprint().as_bytes());
    let command = Command::new(
        "close_disconnected_till",
        key,
        Fingerprint::new(1, &request),
        correlation_id,
    );
    let user = decider.user_id();
    decider
        .run(
            pool,
            "till.manage",
            command,
            move |tx: &mut CommandTx<Retail>| {
                Box::pin(async move {
                    let till = disconnected_till(
                        tx,
                        "SELECT till_id FROM retail.till_sessions WHERE id = $1",
                        till_session_id,
                        "till_session_not_found",
                    )
                    .await?;
                    let till = match till {
                        Ok(till) => till,
                        Err(code) => return Ok(Decision::Refuse { code }),
                    };
                    let closer = Closer {
                        till,
                        user,
                        cashier_session: None,
                        disconnected: true,
                    };
                    count_and_close(tx, closer, till_session_id, counted).await
                })
            },
        )
        .await
}

/// Who counts a till session, and where.
#[derive(Debug, Clone, Copy)]
struct Closer {
    /// The till the session must be of.
    till: Uuid,
    user: Uuid,
    cashier_session: Option<Uuid>,
    /// Whether that till has no connected device (slice 2c).
    disconnected: bool,
}

/// The count and what follows from it, as [`close_till_session`] says.
async fn count_and_close(
    tx: &mut CommandTx<Retail>,
    closer: Closer,
    till_session_id: Uuid,
    counted: Money,
) -> Result<Decision, sqlx::Error> {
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
    if till_id != closer.till {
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
    let manages: bool = tx
        .fetch_scalar(
            sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM organization.member_permissions_v1 \
                             WHERE user_id = $1 AND permission_code = 'till.manage' \
                               AND membership_status = 'active')",
            )
            .bind(closer.user),
        )
        .await?;
    if opener != closer.user && !manages {
        return Ok(Decision::Refuse {
            code: "not_permitted",
        });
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
    let open_orders: bool = tx
        .fetch_scalar(
            sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM retail.restaurant_orders \
                             WHERE till_session_id = $1 AND status = 'open')",
            )
            .bind(till_session_id),
        )
        .await?;
    if open_orders {
        return Ok(Decision::Refuse {
            code: "open_orders_remain",
        });
    }
    let guests_wait: bool = tx
        .fetch_scalar(
            sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM retail.restaurant_guest_orders g \
                   JOIN retail.restaurant_sittings s \
                     ON s.organization_id = g.organization_id AND s.id = g.sitting_id \
                 WHERE s.till_session_id = $1 AND s.state <> 'closed' AND g.state = 'waiting')",
            )
            .bind(till_session_id),
        )
        .await?;
    if guests_wait {
        return Ok(Decision::Refuse {
            code: "guest_orders_waiting",
        });
    }
    close_idle(tx, till_session_id, closer.user).await?;
    let open_bills: bool = tx
        .fetch_scalar(
            sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM retail.restaurant_bills \
                             WHERE till_session_id = $1 AND status = 'open')",
            )
            .bind(till_session_id),
        )
        .await?;
    if open_bills {
        return Ok(Decision::Refuse {
            code: "open_bills_remain",
        });
    }
    let open_ticket_sales: bool = tx
        .fetch_scalar(
            sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM retail.transit_ticket_sales \
                             WHERE till_session_id = $1 AND status = 'open')",
            )
            .bind(till_session_id),
        )
        .await?;
    if open_ticket_sales {
        return Ok(Decision::Refuse {
            code: "open_ticket_sales_remain",
        });
    }
    if state == TillSessionState::Open && own_sales_wait(tx, till_session_id).await? {
        return Ok(Decision::Refuse {
            code: "held_sales_remain",
        });
    }

    let expected: i64 = tx
        .fetch_scalar(sqlx::query_scalar(EXPECTED_CASH).bind(till_session_id))
        .await?;
    let variance = counted
        .amount_minor()
        .checked_sub(expected)
        .ok_or_else(|| sqlx::Error::Protocol("a variance out of range".into()))?;
    let next = state
        .after_count(variance)
        .map_err(|_| sqlx::Error::Protocol("a closed session was checked above".into()))?;

    let count_id = new_id();
    tx.execute(
        sqlx::query(
            "INSERT INTO retail.till_session_counts \
                     (id, organization_id, till_session_id, counted_by_user_id, \
                      cashier_session_ref, expected_cash_minor, counted_cash_minor, \
                      variance_minor, counted_at) \
                     VALUES ($1, $2, $3, $4, $5, $6, $7, $8, clock_timestamp())",
        )
        .bind(count_id)
        .bind(tx.organization_id().as_uuid())
        .bind(till_session_id)
        .bind(closer.user)
        .bind(closer.cashier_session)
        .bind(expected)
        .bind(counted.amount_minor())
        .bind(variance),
    )
    .await?;
    // The count's place in its session (1, 2, …), under the
    // session's lock: the version of the session's cash-up
    // stream, so the worker delivers its variance events in order.
    let count_no: i64 = tx
        .fetch_scalar(
            sqlx::query_scalar(
                "SELECT count(*) FROM retail.till_session_counts \
                             WHERE till_session_id = $1",
            )
            .bind(till_session_id),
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
                .bind(closer.user),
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
    let action = match (next, closer.disconnected) {
        (TillSessionState::Closed, false) => "close_till_session",
        (TillSessionState::Closed, true) => "close_disconnected_till",
        (_, false) => "count_till_session",
        (_, true) => "count_disconnected_till",
    };
    let mut variance_held = json!({
        "till_session_id": till_session_id,
        "count_id": count_id,
        "currency": counted.currency().as_str(),
        "variance_minor": variance,
        "counted_by_user_id": closer.user,
    });
    if closer.disconnected {
        // Approving it on one's own phone takes a step-up too.
        variance_held["till_disconnected"] = json!(true);
    }
    // A later count may still close the session, so a cashier whose
    // count doesn't match isn't told by how much.
    let shows = manages || next == TillSessionState::Closed;
    // Their cash may be in the drawer and is expected in none, so
    // they are named even when the count matches.
    let rejected = rejected_in(tx, till_session_id, shows).await?;
    Ok(Decision::Commit {
        result: json!({
            "till_session_id": till_session_id,
            "state": next.as_str(),
            "currency": counted.currency().as_str(),
            "expected_cash_minor": shows.then_some(expected),
            "counted_cash_minor": counted.amount_minor(),
            "variance_minor": shows.then_some(variance),
            "rejected_sales": rejected,
        }),
        audit: Audit::new(action, "till_session", till_session_id),
        events: match (state, next) {
            (TillSessionState::Counting, TillSessionState::Closed) => {
                vec![Event::new(
                    "till_session.variance_cleared",
                    1,
                    CASH_UP,
                    till_session_id,
                    count_no,
                    json!({
                        "till_session_id": till_session_id,
                        "count_id": count_id,
                    }),
                )]
            }
            (_, TillSessionState::Closed) => vec![],
            _ => vec![Event::new(
                "till_session.variance_held",
                1,
                CASH_UP,
                till_session_id,
                count_no,
                variance_held,
            )],
        },
    })
}

/// Whether this is the first time the close of `till_session_id` was refused
/// because its cashier's offline sales wait for review, so its managers are
/// told once (slice 2f). A system command: nobody asked for it, and a refused
/// close stores nothing but its refusal. Keyed by the session's id.
pub async fn first_held_sales_refusal(
    pool: &PgPool,
    cashier: &Cashier,
    correlation_id: &str,
    till_session_id: Uuid,
) -> Result<bool, CommandError> {
    let command = SystemCommand::new(
        "alert_held_sales",
        till_session_id,
        Fingerprint::new(1, till_session_id.as_bytes()),
        correlation_id,
    );
    let alerted = CommandTx::run_system(
        pool,
        cashier.organization_id(),
        command,
        move |_: &mut CommandTx<Retail>| {
            Box::pin(async move {
                Ok(Decision::Commit {
                    result: json!({ "till_session_id": till_session_id }),
                    audit: Audit::new("alert_held_sales", "till_session", till_session_id),
                    events: vec![],
                })
            })
        },
    )
    .await?;
    Ok(!alerted.replayed)
}

/// An approved till variance, as workflow's `approval.decided` v1 carries it.
#[derive(Debug, Clone, Copy)]
pub struct ApprovedVariance {
    pub approval_id: Uuid,
    pub till_session_id: Uuid,
    pub count_id: Uuid,
    pub approver_user_id: Uuid,
}

/// `close_approved_variance`: a system command keyed by the
/// `approval.decided` event's id (DEC-37; R4: the approval authorizes this
/// one close, and retail rechecks it). Closes the session with the approved
/// count's figures, `variance_approval_ref` set to the approval and closed by
/// the approver, only while the session is counting and that count is still
/// its latest. Stored refusal: `approval_stale` (the session closed, or was
/// counted again, since).
pub async fn close_approved_variance(
    pool: &PgPool,
    organization_id: OrganizationId,
    event_id: Uuid,
    correlation_id: &str,
    approved: ApprovedVariance,
) -> Result<Completed, CommandError> {
    let mut canonical = approved.approval_id.as_bytes().to_vec();
    canonical.extend_from_slice(approved.till_session_id.as_bytes());
    canonical.extend_from_slice(approved.count_id.as_bytes());
    canonical.extend_from_slice(approved.approver_user_id.as_bytes());
    let command = SystemCommand::new(
        "close_approved_variance",
        event_id,
        Fingerprint::new(1, &canonical),
        correlation_id,
    );
    CommandTx::run_system(
        pool,
        organization_id,
        command,
        move |tx: &mut CommandTx<Retail>| {
            Box::pin(async move {
                let session = approved.till_session_id;
                let state: Option<(String,)> = tx
                    .fetch_optional(
                        sqlx::query_as(
                            "SELECT state FROM retail.till_sessions WHERE id = $1 FOR UPDATE",
                        )
                        .bind(session),
                    )
                    .await?;
                if state.as_ref().map(|(s,)| s.as_str()) != Some("counting") {
                    return Ok(Decision::Refuse {
                        code: "approval_stale",
                    });
                }
                let latest: Option<(Uuid, i64, i64, i64)> = tx
                    .fetch_optional(
                        sqlx::query_as(
                            "SELECT id, expected_cash_minor, counted_cash_minor, variance_minor \
                             FROM retail.till_session_counts WHERE till_session_id = $1 \
                             ORDER BY counted_at DESC, id DESC LIMIT 1",
                        )
                        .bind(session),
                    )
                    .await?;
                let Some((count, expected, counted, variance)) = latest else {
                    return Ok(Decision::Refuse {
                        code: "approval_stale",
                    });
                };
                if count != approved.count_id {
                    return Ok(Decision::Refuse {
                        code: "approval_stale",
                    });
                }
                tx.execute(
                    sqlx::query(
                        "UPDATE retail.till_sessions SET state = 'closed', \
                         expected_cash_minor = $2, counted_cash_minor = $3, variance_minor = $4, \
                         variance_approval_ref = $5, closed_at = clock_timestamp(), \
                         closed_by_user_id = $6, version = version + 1 WHERE id = $1",
                    )
                    .bind(session)
                    .bind(expected)
                    .bind(counted)
                    .bind(variance)
                    .bind(approved.approval_id)
                    .bind(approved.approver_user_id),
                )
                .await?;
                Ok(Decision::Commit {
                    result: json!({
                        "till_session_id": session,
                        "state": "closed",
                        "variance_minor": variance,
                        "variance_approval_ref": approved.approval_id,
                    }),
                    audit: Audit::new("close_approved_variance", "till_session", session),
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
    pub branch_id: Uuid,
    pub state: String,
    pub currency: String,
    pub float_minor: i64,
    /// Only for a caller holding `till.manage`: a cashier counts without
    /// knowing what to find (Mwapsam, 1 Jan 2027).
    pub expected_cash_minor: Option<i64>,
    /// Cash refunds paid out of this session's drawer, whatever day their
    /// sales were made; a cashier sees it (Mwapsam, 2 Jan 2027).
    pub cash_refunds_paid_minor: i64,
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
                "SELECT s.id AS till_session_id, s.till_id, s.branch_ref AS branch_id, s.state, s.currency::text AS currency, \
                        s.float_minor, \
                        CASE WHEN EXISTS (SELECT 1 FROM organization.member_permissions_v1 \
                                          WHERE user_id = $2 AND permission_code = 'till.manage' \
                                            AND membership_status = 'active') THEN \
                          (SELECT coalesce(sum(CASE WHEN m.kind IN ('change_out', 'refund_out', 'abandon_out') \
                                                    THEN -m.amount_minor \
                                                    ELSE m.amount_minor END), 0)::bigint \
                           FROM retail.cash_movements m WHERE m.till_session_id = s.id) END \
                            AS expected_cash_minor, \
                        (SELECT coalesce(sum(r.amount_minor), 0)::bigint \
                         FROM retail.cash_movements r \
                         WHERE r.till_session_id = s.id AND r.kind = 'refund_out') \
                            AS cash_refunds_paid_minor, \
                        s.opened_by_user_id, \
                        to_char(s.opened_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"') \
                            AS opened_at \
                 FROM retail.till_sessions s \
                 WHERE s.till_id = $1 AND s.state IN ('open', 'counting')",
            )
            .bind(cashier.till_id())
            .bind(cashier.user_id()),
        )
        .await?;
    tx.finish().await?;
    Ok(session)
}

/// Who asks for the disconnected tills: a member with `till.manage` sees every
/// branch's; a till where a cashier is signed in, its own branch's only.
#[derive(Debug, Clone, Copy)]
pub enum DisconnectedReader<'a> {
    Member(&'a SignedIn),
    Terminal(&'a Cashier),
}

/// The unclosed session of a till with no connected device, with what is
/// still open in it. Never what its drawer should hold: a count is made blind.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, sqlx::FromRow)]
pub struct DisconnectedTill {
    pub till_session_id: Uuid,
    pub till_id: Uuid,
    pub till_code: String,
    pub till_name: String,
    pub branch_id: Option<Uuid>,
    pub opened_by_user_id: Uuid,
    pub opened_at: String,
    pub state: String,
    pub currency: String,
    /// Each to void or cancel before the session can close, oldest first; the
    /// first 100.
    #[sqlx(json)]
    pub open_items: Vec<Value>,
}

/// The sessions [`close_disconnected_till`] closes, oldest first, the first
/// 100 (slice 2c).
pub async fn disconnected_till_sessions(
    pool: &PgPool,
    reader: DisconnectedReader<'_>,
) -> Result<Vec<DisconnectedTill>, CommandError> {
    let (mut tx, at_till) = match reader {
        DisconnectedReader::Member(member) => (
            ReadTx::<Retail>::begin_member(pool, member, Some("till.manage")).await?,
            None,
        ),
        DisconnectedReader::Terminal(cashier) => (
            ReadTx::<Retail>::begin_pos(pool, cashier, Some(OPERATE)).await?,
            Some(cashier.till_id()),
        ),
    };
    let sessions = tx
        .fetch_all(
            sqlx::query_as(
                "SELECT s.id AS till_session_id, s.till_id, t.code AS till_code, \
                        t.name AS till_name, s.branch_ref AS branch_id, s.opened_by_user_id, \
                        to_char(s.opened_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"') \
                          AS opened_at, \
                        s.state, s.currency::text AS currency, \
                        coalesce((SELECT json_agg(json_build_object( \
                            'kind', i.kind, 'id', i.id, 'total_minor', i.total_minor) \
                            ORDER BY i.id) \
                          FROM (SELECT * FROM ( \
                            SELECT 'sale' AS kind, id, payable_minor AS total_minor FROM retail.pos_sales \
                              WHERE till_session_id = s.id AND state = 'open' \
                            UNION ALL \
                            SELECT 'order', id, NULL FROM retail.restaurant_orders \
                              WHERE till_session_id = s.id AND status = 'open' \
                            UNION ALL \
                            SELECT 'guest_order', g.id, NULL \
                              FROM retail.restaurant_guest_orders g \
                              JOIN retail.restaurant_sittings gs \
                                ON gs.organization_id = g.organization_id AND gs.id = g.sitting_id \
                              WHERE gs.till_session_id = s.id AND g.state = 'waiting' \
                            UNION ALL \
                            SELECT 'bill', id, total_minor FROM retail.restaurant_bills \
                              WHERE till_session_id = s.id AND status = 'open' \
                            UNION ALL \
                            SELECT 'ticket_sale', id, total_minor \
                              FROM retail.transit_ticket_sales \
                              WHERE till_session_id = s.id AND status = 'open') every \
                            ORDER BY id LIMIT 100) i), '[]'::json) AS open_items \
                 FROM retail.till_sessions s JOIN retail.tills t ON t.id = s.till_id \
                 WHERE s.state <> 'closed' \
                   AND NOT EXISTS (SELECT 1 FROM shared.connected_tills_v1 c \
                                   WHERE c.till_id = s.till_id) \
                   AND ($1::uuid IS NULL OR s.branch_ref IS NOT DISTINCT FROM \
                        (SELECT branch_ref FROM retail.tills WHERE id = $1)) \
                 ORDER BY s.opened_at, s.id LIMIT 100"
            )
            .bind(at_till),
        )
        .await?;
    tx.finish().await?;
    Ok(sessions)
}
