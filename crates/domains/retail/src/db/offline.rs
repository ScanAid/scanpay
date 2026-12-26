//! Offline sales (Phase 3; POS-21, POS-23; V17 and V28, decided 25 Dec 2026):
//! `sync_sale` takes a cash sale a device made without a connection.

use scanpay_tx::{
    Audit, Cashier, Command, CommandError, CommandTx, Completed, Decision, Fingerprint, ReadTx,
    SignedIn, domain::Retail,
};
use scanpay_types::{IdempotencyKey, Money};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use super::sale::{
    SaleContext, SaleLineRequest, apply_tender, currency, insert_sale, lock_sale, lock_sale_id,
    price_lines, refuse, sale_id_in_use, sale_json,
};
use crate::domain::{
    offline::{OfflineRefusal, check_offline_sale, check_provisional_reference},
    product::PRICE_MAX,
    sale::{
        Balance, ClientFigures, SaleLine, SaleState, TenderIntent, TenderKind, check_lines,
        payable, settle_tender, void_reason,
    },
};

const CREATE: &str = "sale.create";
/// POS-22 (decided 25 Dec 2026): an Owner or Manager resolves the queue.
const REVIEW: &str = "sync.review";

/// One line of an offline sale: the product, the quantity and the unit price
/// the device charged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OfflineLine {
    pub product_id: Uuid,
    pub quantity: u32,
    pub unit_price_minor: i64,
}

/// A cash sale a device made offline, as it syncs it: the id it made, what it
/// sold, when it says it was made (Unix milliseconds), the provisional
/// reference it printed and the cash figures it showed the customer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OfflineSale {
    pub sale_id: Uuid,
    pub lines: Vec<OfflineLine>,
    pub made_at_ms: i64,
    pub provisional_ref: String,
    pub figures: ClientFigures,
}

/// The reasons an offline sale waits for a person, in their fixed order.
const REASON_ORDER: [&str; 5] = [
    "too_old",
    "price_changed",
    "product_inactive",
    "session_closed",
    "sale_exists",
];

/// `sync_sale` (POS-21, POS-22, POS-23; V17, V28): permission `sale.create`,
/// by the till session's opener at the device's till (`not_permitted`),
/// keyed by the sale id, so a retry replays the stored answer and the same
/// id with a different sale is refused (`IdempotencyConflict`).
///
/// A sale that needs no review is created and completed with one cash tender
/// and a receipt in one transaction, as an online sale would be, and the
/// device's provisional reference (`P-<till code>-<counter>`) is recorded
/// against it: the answer is the sale, with its `provisional_reference` and
/// `made_at_ms`.
///
/// A sale that needs a person's decision is **held whole, never refused and
/// never dropped** (POS-22): it is older than 72 hours (`too_old`), a unit
/// price differs from the catalogue's now (`price_changed`), a product is no
/// longer sold (`product_inactive`) or it has no session to go on
/// (`session_closed`: the till has none open, the open one is another
/// cashier's, or it began after the sale was made). The answer is `{"status": "held_for_review",
/// "reasons": [...], ...}` and nothing else is created; an Owner or Manager
/// accepts or rejects it ([`accept_held_sale`], [`reject_held_sale`]). A
/// sale from a revoked device never gets this far: the device is refused
/// first.
///
/// Refused and stored, with nothing created, as for any command:
/// `sale_id_invalid`, `provisional_reference_invalid`,
/// `provisional_reference_taken` (another sale of this device holds it,
/// held or not), `product_not_found`, `currency_mismatch`, the malformed-line
/// codes (a unit price outside 1 to 100,000,000 is `amount_out_of_range`), and
/// the cash codes (`total_mismatch`, `change_mismatch`,
/// `underpaid`), judged on the prices the device charged. Audited as
/// `sync_sale` or `hold_sale`. `made_at_invalid` (more than 2 minutes ahead
/// of the server's clock) is refused **without being stored**, since a retry
/// can pass as time goes by. The tax rate is the one in force when the device
/// made the sale.
pub async fn sync_sale(
    pool: &PgPool,
    cashier: &Cashier,
    correlation_id: &str,
    sale: &OfflineSale,
) -> Result<Completed, CommandError> {
    // One clock for every time check: the database's, read once, so the
    // checks before and inside the transaction can never disagree.
    let clock_ms: i64 =
        sqlx::query_scalar("SELECT (extract(epoch FROM clock_timestamp()) * 1000)::bigint")
            .fetch_one(pool)
            .await?;
    sync_sale_at(pool, cashier, correlation_id, sale, clock_ms).await
}

/// [`sync_sale`] with the clock given, in Unix milliseconds: the only clock
/// the sale's age and its time are judged against (a seam for tests).
pub async fn sync_sale_at(
    pool: &PgPool,
    cashier: &Cashier,
    correlation_id: &str,
    sale: &OfflineSale,
    clock_ms: i64,
) -> Result<Completed, CommandError> {
    let quantities: Vec<u32> = sale.lines.iter().map(|l| l.quantity).collect();
    check_lines(&quantities).map_err(|e| CommandError::Refused(e.code()))?;
    // Whether a sale is from the future depends on the clock, so a refusal
    // for it is not stored under the sale id (a retry is checked again).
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
        "{}\n{}\n{}\n{}\n{}\n{}",
        sale.sale_id,
        sale.made_at_ms,
        sale.provisional_ref,
        sale.figures.payable.amount_minor(),
        sale.figures.cash_received.amount_minor(),
        sale.figures.change.amount_minor(),
    );
    for line in &sale.lines {
        canonical.push_str(&format!(
            "\n{}:{}:{}",
            line.product_id, line.quantity, line.unit_price_minor
        ));
    }
    let command = Command::new(
        "sync_sale",
        key,
        Fingerprint::new(1, canonical.as_bytes()),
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
        CREATE,
        command,
        |tx: &mut CommandTx<Retail>| {
            let sale = sale.clone();
            Box::pin(async move {
                // One reference names one sale of one device, and two syncs
                // of the same device may arrive together: serialize them
                // before either table is read, until commit.
                lock_device_references(tx, device_id).await?;
                let too_old = match check_offline_sale(sale.sale_id, sale.made_at_ms, clock_ms) {
                    Ok(()) => false,
                    Err(OfflineRefusal::SaleTooOld) => true,
                    Err(e) => return refuse(e.code()),
                };

                // A session that is not the syncing cashier's, or that began after
                // the sale was made (the sale belongs to an earlier session, whose
                // cash was counted when it closed), is no session for this sale:
                // it waits for review (V17).
                let session: Option<(Uuid, String, Uuid, String, i64)> = tx
                    .fetch_optional(
                        sqlx::query_as(
                            "SELECT id, state, opened_by_user_id, currency::text, \
                                    (extract(epoch FROM opened_at) * 1000)::bigint \
                             FROM retail.till_sessions \
                             WHERE till_id = $1 AND state IN ('open', 'counting') FOR SHARE",
                        )
                        .bind(device_till),
                    )
                    .await?;
                let open_session = match session {
                    Some((id, state, opener, session_currency, opened_ms))
                        if state == "open" && opener == user_id && sale.made_at_ms >= opened_ms =>
                    {
                        Some((id, currency(&session_currency)?))
                    }
                    _ => None,
                };
                let sale_currency =
                    open_session.map_or_else(|| sale.figures.payable.currency(), |(_, c)| c);

                let till_code: String = tx
                    .fetch_scalar(
                        sqlx::query_scalar("SELECT code FROM retail.tills WHERE id = $1")
                            .bind(device_till),
                    )
                    .await?;
                if let Err(e) = check_provisional_reference(&sale.provisional_ref, &till_code) {
                    return refuse(e.code());
                }
                let taken: Option<(Uuid,)> = tx
                    .fetch_optional(
                        sqlx::query_as(
                            "SELECT sale_id FROM retail.offline_sales \
                             WHERE device_ref = $1 AND provisional_ref = $2 \
                             UNION ALL \
                             SELECT sale_id FROM retail.held_sales \
                             WHERE device_ref = $1 AND provisional_ref = $2",
                        )
                        .bind(device_id)
                        .bind(&sale.provisional_ref),
                    )
                    .await?;
                if taken.is_some() {
                    return refuse("provisional_reference_taken");
                }

                let requests: Vec<SaleLineRequest> = sale
                    .lines
                    .iter()
                    .map(|l| SaleLineRequest {
                        product_id: l.product_id,
                        quantity: l.quantity,
                    })
                    .collect();
                let priced = match price_lines(tx, &requests, sale_currency, true).await? {
                    Ok(priced) => priced,
                    Err(code) => return refuse(code),
                };
                if sale.lines.iter().any(|l| l.unit_price_minor < 0) {
                    return refuse("amount_negative");
                }
                // A sale line holds 1 to 100,000,000 ngwee: a price outside that
                // could never be accepted from the queue.
                if sale
                    .lines
                    .iter()
                    .any(|l| !(1..=PRICE_MAX).contains(&l.unit_price_minor))
                {
                    return refuse("amount_out_of_range");
                }
                let price_changed = priced
                    .iter()
                    .zip(&sale.lines)
                    .any(|(p, device)| p.2.unit_price.amount_minor() != device.unit_price_minor);
                let ids: Vec<Uuid> = requests.iter().map(|r| r.product_id).collect();
                let inactive: bool = tx
                    .fetch_scalar(
                        sqlx::query_scalar(
                            "SELECT EXISTS (SELECT 1 FROM retail.products \
                             WHERE id = ANY($1) AND NOT active)",
                        )
                        .bind(&ids),
                    )
                    .await?;

                // What the device charged, and the cash it showed, must add up
                // on their own, whatever is decided later.
                let device_lines: Vec<SaleLine> = sale
                    .lines
                    .iter()
                    .map(|l| SaleLine {
                        quantity: l.quantity,
                        unit_price: Money::new(l.unit_price_minor, sale_currency),
                    })
                    .collect();
                let device_total = match payable(&device_lines) {
                    Ok(total) if total.amount_minor() > 0 => total,
                    Ok(_) => return refuse("amount_out_of_range"),
                    Err(e) => return refuse(e.code()),
                };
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
                    payable: device_total,
                    applied: Money::new(0, sale_currency),
                    tenders: 0,
                };
                if let Err(e) = settle_tender(balance, intent.clone(), false) {
                    return refuse(e.code());
                }

                // A sale id names one sale: one that an online sale (or an
                // earlier held sale) already uses waits for a person.
                let exists = sale_id_in_use(tx, sale.sale_id).await?;
                let reasons: Vec<&str> = REASON_ORDER
                    .into_iter()
                    .filter(|r| match *r {
                        "too_old" => too_old,
                        "price_changed" => price_changed,
                        "product_inactive" => inactive,
                        "sale_exists" => exists,
                        _ => open_session.is_none(),
                    })
                    .collect();
                let organization = tx.organization_id().as_uuid();

                if !reasons.is_empty() {
                    let lines = Value::Array(
                        sale.lines
                            .iter()
                            .map(|l| {
                                json!({
                                    "product_id": l.product_id,
                                    "quantity": l.quantity,
                                    "unit_price_minor": l.unit_price_minor,
                                })
                            })
                            .collect(),
                    );
                    let reason_list: Vec<String> =
                        reasons.iter().map(|r| (*r).to_owned()).collect();
                    tx.execute(
                        sqlx::query(
                            "INSERT INTO retail.held_sales \
                             (organization_id, sale_id, device_ref, till_id, synced_by_user_id, \
                              cashier_session_ref, provisional_ref, made_at, held_at, reasons, \
                              currency, lines, payable_minor, cash_received_minor, change_minor) \
                             VALUES ($1, $2, $3, $4, $5, $6, $7, \
                                     to_timestamp($8::double precision / 1000.0), \
                                     clock_timestamp(), $9, $10, $11, $12, $13, $14)",
                        )
                        .bind(organization)
                        .bind(sale.sale_id)
                        .bind(device_id)
                        .bind(device_till)
                        .bind(user_id)
                        .bind(cashier_session)
                        .bind(&sale.provisional_ref)
                        .bind(sale.made_at_ms)
                        .bind(&reason_list)
                        .bind(sale_currency.as_str())
                        .bind(&lines)
                        .bind(device_total.amount_minor())
                        .bind(sale.figures.cash_received.amount_minor())
                        .bind(sale.figures.change.amount_minor()),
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
                        audit: Audit::new("hold_sale", "held_sale", sale.sale_id),
                        events: vec![],
                    });
                }

                let Some((session_id, session_currency)) = open_session else {
                    return Err(sqlx::Error::RowNotFound);
                };
                let context = SaleContext {
                    sale_id: sale.sale_id,
                    session_id,
                    user_id,
                    device_id,
                    cashier_session,
                    currency: session_currency,
                };
                if let Err(code) =
                    insert_sale(tx, context, priced, None, Some(sale.made_at_ms)).await?
                {
                    return refuse(code);
                }
                let Some(locked) = lock_sale(tx, sale.sale_id).await? else {
                    return Err(sqlx::Error::RowNotFound);
                };
                // Recorded first, so completing the sale knows when it was made.
                record_offline(
                    tx,
                    sale.sale_id,
                    device_id,
                    device_till,
                    &sale.provisional_ref,
                    sale.made_at_ms,
                    &[],
                )
                .await?;
                let decided = apply_tender(
                    tx,
                    sale.sale_id,
                    locked,
                    intent,
                    false,
                    user_id,
                    "sync_sale",
                )
                .await?;
                let Decision::Commit { audit, events, .. } = decided else {
                    return Ok(decided);
                };
                Ok(Decision::Commit {
                    result: sale_json(tx, sale.sale_id).await?,
                    audit,
                    events,
                })
            })
        },
    )
    .await
}

/// Takes the transaction-scoped lock of a device's provisional references:
/// every path that creates or accepts one takes it before reading either
/// `offline_sales` or `held_sales`, and keeps it until commit.
async fn lock_device_references(
    tx: &mut CommandTx<Retail>,
    device_id: Uuid,
) -> Result<(), sqlx::Error> {
    tx.execute(
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(format!("device_refs:{device_id}")),
    )
    .await?;
    Ok(())
}

/// Records, once, the link between a synced sale and the device's
/// provisional reference, with the reasons it waited for review (none for a
/// sale accepted on arrival).
async fn record_offline(
    tx: &mut CommandTx<Retail>,
    sale_id: Uuid,
    device_id: Uuid,
    till_id: Uuid,
    provisional_ref: &str,
    made_at_ms: i64,
    flags: &[String],
) -> Result<(), sqlx::Error> {
    let organization = tx.organization_id().as_uuid();
    tx.execute(
        sqlx::query(
            "INSERT INTO retail.offline_sales \
             (organization_id, sale_id, device_ref, till_id, provisional_ref, made_at, \
              synced_at, flags) \
             VALUES ($1, $2, $3, $4, $5, to_timestamp($6::double precision / 1000.0), \
                     clock_timestamp(), $7)",
        )
        .bind(organization)
        .bind(sale_id)
        .bind(device_id)
        .bind(till_id)
        .bind(provisional_ref)
        .bind(made_at_ms)
        .bind(flags),
    )
    .await?;
    Ok(())
}

/// A held sale as the decision reads it.
#[derive(sqlx::FromRow)]
struct Held {
    status: String,
    till_id: Uuid,
    device_ref: Uuid,
    synced_by_user_id: Uuid,
    cashier_session_ref: Uuid,
    provisional_ref: String,
    made_at_ms: i64,
    reasons: Vec<String>,
    lines: Value,
    payable_minor: i64,
    cash_received_minor: i64,
    change_minor: i64,
}

const HELD: &str = "SELECT status, till_id, device_ref, synced_by_user_id, cashier_session_ref, \
                    provisional_ref, (extract(epoch FROM made_at) * 1000)::bigint AS made_at_ms, \
                    reasons, lines, payable_minor, cash_received_minor, change_minor \
                    FROM retail.held_sales WHERE sale_id = $1 FOR UPDATE";

/// `accept_held_sale` (POS-22; V17): permission `sync.review` (Owner,
/// Manager), sensitive, keyed by the caller's `Idempotency-Key`. The held
/// sale becomes a sale **at the prices the device charged** and its cash
/// figures, made by the cashier who synced it at that device, completed with
/// a receipt, and its reasons are kept as its `review_flags`. Its cash goes
/// on the till's session open now. Stored refusals: `held_sale_not_found`
/// (also another organization's), `held_sale_not_open` (already accepted or
/// rejected), `self_review` (the member who synced it), `session_closed` (the
/// till has no open session: open one, then accept). Audited.
pub async fn accept_held_sale(
    pool: &PgPool,
    signed_in: &SignedIn,
    key: IdempotencyKey,
    correlation_id: &str,
    sale_id: Uuid,
) -> Result<Completed, CommandError> {
    let command = Command::new(
        "accept_held_sale",
        key,
        Fingerprint::new(1, sale_id.to_string().as_bytes()),
        correlation_id,
    )
    .sensitive()
    .target("held_sale", sale_id);
    let reviewer = signed_in.user_id();
    CommandTx::run_member(
        pool,
        signed_in,
        REVIEW,
        command,
        move |tx: &mut CommandTx<Retail>| {
            Box::pin(async move {
                let held: Option<Held> = tx
                    .fetch_optional(sqlx::query_as(HELD).bind(sale_id))
                    .await?;
                let Some(held) = held else {
                    return refuse("held_sale_not_found");
                };
                if held.status != "held" {
                    return refuse("held_sale_not_open");
                }
                if held.synced_by_user_id == reviewer {
                    return refuse("self_review");
                }
                lock_device_references(tx, held.device_ref).await?;
                // The id is already a sale (an online sale took it): it cannot
                // be accepted over it. A reviewer who finds a duplicate rejects
                // this one; nothing is recorded twice.
                lock_sale_id(tx, sale_id).await?;
                let taken: bool = tx
                    .fetch_scalar(
                        sqlx::query_scalar(
                            "SELECT EXISTS (SELECT 1 FROM retail.pos_sales WHERE id = $1)",
                        )
                        .bind(sale_id),
                    )
                    .await?;
                if taken {
                    return refuse("sale_exists");
                }
                let session: Option<(Uuid, String)> = tx
                    .fetch_optional(
                        sqlx::query_as(
                            "SELECT id, currency::text FROM retail.till_sessions \
                             WHERE till_id = $1 AND state = 'open' FOR SHARE",
                        )
                        .bind(held.till_id),
                    )
                    .await?;
                let Some((session_id, session_currency)) = session else {
                    return refuse("session_closed");
                };
                let session_currency = currency(&session_currency)?;

                let device_lines: Vec<(Uuid, u32, i64)> = held
                    .lines
                    .as_array()
                    .ok_or_else(|| sqlx::Error::Protocol("held lines are not a list".into()))?
                    .iter()
                    .map(|l| {
                        Some((
                            l["product_id"].as_str()?.parse().ok()?,
                            u32::try_from(l["quantity"].as_i64()?).ok()?,
                            l["unit_price_minor"].as_i64()?,
                        ))
                    })
                    .collect::<Option<_>>()
                    .ok_or_else(|| sqlx::Error::Protocol("a held line is malformed".into()))?;
                let requests: Vec<SaleLineRequest> = device_lines
                    .iter()
                    .map(|&(product_id, quantity, _)| SaleLineRequest {
                        product_id,
                        quantity,
                    })
                    .collect();
                let catalogue = match price_lines(tx, &requests, session_currency, true).await? {
                    Ok(priced) => priced,
                    Err(code) => return refuse(code),
                };
                // The price paid, not the catalogue's.
                let priced = catalogue
                    .into_iter()
                    .zip(&device_lines)
                    .map(|((line, name, _), &(_, quantity, price))| {
                        (
                            line,
                            name,
                            SaleLine {
                                quantity,
                                unit_price: Money::new(price, session_currency),
                            },
                        )
                    })
                    .collect();
                let context = SaleContext {
                    sale_id,
                    session_id,
                    user_id: held.synced_by_user_id,
                    device_id: held.device_ref,
                    cashier_session: held.cashier_session_ref,
                    currency: session_currency,
                };
                if let Err(code) =
                    insert_sale(tx, context, priced, None, Some(held.made_at_ms)).await?
                {
                    return refuse(code);
                }
                let Some(locked) = lock_sale(tx, sale_id).await? else {
                    return Err(sqlx::Error::RowNotFound);
                };
                let intent = TenderIntent {
                    payable: Money::new(held.payable_minor, session_currency),
                    amount: None,
                    kind: TenderKind::Cash {
                        received: Money::new(held.cash_received_minor, session_currency),
                        change: Money::new(held.change_minor, session_currency),
                    },
                };
                record_offline(
                    tx,
                    sale_id,
                    held.device_ref,
                    held.till_id,
                    &held.provisional_ref,
                    held.made_at_ms,
                    &held.reasons,
                )
                .await?;
                let decided = apply_tender(
                    tx,
                    sale_id,
                    locked,
                    intent,
                    false,
                    held.synced_by_user_id,
                    "accept_held_sale",
                )
                .await?;
                let Decision::Commit { audit, events, .. } = decided else {
                    return Ok(decided);
                };
                tx.execute(
                    sqlx::query(
                        "UPDATE retail.held_sales SET status = 'accepted', \
                         resolved_by_user_id = $2, resolved_at = clock_timestamp(), \
                         version = version + 1 WHERE sale_id = $1",
                    )
                    .bind(sale_id)
                    .bind(reviewer),
                )
                .await?;
                Ok(Decision::Commit {
                    result: sale_json(tx, sale_id).await?,
                    audit,
                    events,
                })
            })
        },
    )
    .await
}

/// `reject_held_sale` (POS-22; V17): permission `sync.review`, sensitive,
/// with a reason of 1 to 200 characters (`reason_required`,
/// `reason_too_long`, `reason_invalid`, refused before the transaction). The
/// held sale stays as a record with who rejected it, when and why, and
/// **never becomes a sale**: no receipt, cash or stock. The printed
/// provisional receipt stays the customer's, so the shop settles it itself.
/// Stored refusals: `held_sale_not_found`, `held_sale_not_open`,
/// `self_review`. Audited.
pub async fn reject_held_sale(
    pool: &PgPool,
    signed_in: &SignedIn,
    key: IdempotencyKey,
    correlation_id: &str,
    sale_id: Uuid,
    reason: &str,
) -> Result<Completed, CommandError> {
    let reason = void_reason(reason).map_err(|e| CommandError::Refused(e.code()))?;
    let command = Command::new(
        "reject_held_sale",
        key,
        Fingerprint::new(1, format!("{sale_id}\n{reason}").as_bytes()),
        correlation_id,
    )
    .sensitive()
    .target("held_sale", sale_id);
    let reviewer = signed_in.user_id();
    CommandTx::run_member(
        pool,
        signed_in,
        REVIEW,
        command,
        move |tx: &mut CommandTx<Retail>| {
            let reason = reason.clone();
            Box::pin(async move {
                let held: Option<Held> = tx
                    .fetch_optional(sqlx::query_as(HELD).bind(sale_id))
                    .await?;
                let Some(held) = held else {
                    return refuse("held_sale_not_found");
                };
                if held.status != "held" {
                    return refuse("held_sale_not_open");
                }
                if held.synced_by_user_id == reviewer {
                    return refuse("self_review");
                }
                tx.execute(
                    sqlx::query(
                        "UPDATE retail.held_sales SET status = 'rejected', \
                         resolved_by_user_id = $2, resolved_at = clock_timestamp(), \
                         reject_reason = $3, version = version + 1 WHERE sale_id = $1",
                    )
                    .bind(sale_id)
                    .bind(reviewer)
                    .bind(&reason),
                )
                .await?;
                Ok(Decision::Commit {
                    result: json!({
                        "sale_id": sale_id,
                        "status": "rejected",
                        "reject_reason": reason,
                        "provisional_reference": held.provisional_ref,
                        "reasons": held.reasons,
                    }),
                    audit: Audit::new("reject_held_sale", "held_sale", sale_id),
                    events: vec![],
                })
            })
        },
    )
    .await
}

/// A page of the review queue.
#[derive(Debug)]
pub struct HeldPage {
    pub held: Vec<Value>,
    pub next_cursor: Option<Uuid>,
}

/// `list_held_sales` (POS-22): permission `sync.review`. Newest first (by
/// sale id, a UUID v7 made when the sale was), a page at a time, optionally
/// only `held`, `accepted` or `rejected` ones. Each row has its reasons, its
/// lines at the prices the device charged, the cash figures, who synced it
/// and, once decided, who decided it, when and why.
pub async fn list_held_sales(
    pool: &PgPool,
    signed_in: &SignedIn,
    status: Option<&str>,
    after: Option<Uuid>,
    limit: u16,
) -> Result<HeldPage, CommandError> {
    let mut tx = ReadTx::<Retail>::begin_member(pool, signed_in, Some(REVIEW)).await?;
    let rows: Vec<(Uuid, String)> = tx
        .fetch_all(
            sqlx::query_as(
                "SELECT h.sale_id, json_build_object( \
                   'sale_id', h.sale_id, 'status', h.status, 'reasons', h.reasons, \
                   'provisional_reference', h.provisional_ref, \
                   'made_at_ms', (extract(epoch FROM h.made_at) * 1000)::bigint, \
                   'held_at', to_char(h.held_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'), \
                   'synced_by_user_id', h.synced_by_user_id, 'till_id', h.till_id, \
                   'currency', h.currency, 'payable_minor', h.payable_minor, \
                   'cash_received_minor', h.cash_received_minor, 'change_minor', h.change_minor, \
                   'lines', h.lines, 'resolved_by_user_id', h.resolved_by_user_id, \
                   'resolved_at', to_char(h.resolved_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'), \
                   'reject_reason', h.reject_reason)::text \
                 FROM retail.held_sales h \
                 WHERE ($1::text IS NULL OR h.status = $1) \
                   AND ($2::uuid IS NULL OR h.sale_id < $2) \
                 ORDER BY h.sale_id DESC LIMIT $3",
            )
            .bind(status)
            .bind(after)
            .bind(i64::from(limit) + 1),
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
