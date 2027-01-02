//! Offline sales (Phase 3; POS-21, POS-23; V17 and V28, decided 25 Dec 2026):
//! `sync_sale` takes a cash sale a device made without a connection.

use scanpay_tx::{
    Audit, Cashier, Command, CommandError, CommandTx, Completed, Decision, Fingerprint, ReadTx,
    domain::Retail,
};
use scanpay_types::{Currency, IdempotencyKey, Money};
use serde_json::{Value, json};
use sqlx::PgPool;

use super::decider::Decider;
use super::organization_product::require_product;
use super::sale::SaleReader;
use scanpay_types::Product;
use uuid::Uuid;

use super::sale::{
    SaleContext, SaleLineRequest, Tendering, apply_tender, currency, insert_sale, lock_sale,
    lock_sale_id, price_lines, refuse, sale_id_in_use, sale_json,
};
use super::stock::count_unclear;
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
    /// The till session it was made in, as the app kept it with the sale;
    /// none from an app that doesn't send one.
    pub till_session_id: Option<Uuid>,
}

/// The reasons an offline sale waits for a person, in their fixed order.
const REASON_ORDER: [&str; 7] = [
    "too_old",
    "price_changed",
    "product_inactive",
    "session_closed",
    "made_by_unverified",
    "sale_exists",
    "stock_count_unclear",
];

/// What a reviewer says about stock when accepting an offline sale a count
/// may already cover (V17, decided 26 Dec 2026): the count is stamped with
/// when it was recorded, not when the shelf was counted, so a person says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StockDecision {
    /// The count missed these units: take them out as for any sale.
    Deduct,
    /// The count already holds these units: do not take them out again.
    Skip,
}

impl StockDecision {
    /// The request's word for it.
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "deduct" => Some(Self::Deduct),
            "skip" => Some(Self::Skip),
            _ => None,
        }
    }

    fn word(self) -> &'static str {
        match self {
            Self::Deduct => "deduct",
            Self::Skip => "skip",
        }
    }
}

/// Whether the held sale needs the reviewer's stock decision and, if it
/// does, who skips: `Ok(Some(reviewer))` for `Skip`, `Ok(None)` to take the
/// units out. A sale no count came after needs none (`Ok(None)`, and a given
/// decision changes nothing). Locks the sale's stock levels first.
async fn stock_choice(
    tx: &mut CommandTx<Retail>,
    held: &Held,
    decision: Option<StockDecision>,
    reviewer: Uuid,
) -> Result<Result<Option<Uuid>, &'static str>, sqlx::Error> {
    let products = held_products(&held.lines)?;
    lock_till_for_stock(tx, held.till_id, true).await?;
    if !count_unclear(tx, held.till_id, &products, held.made_at_ms).await? {
        return Ok(Ok(None));
    }
    Ok(match decision {
        None => Err("stock_decision_required"),
        Some(StockDecision::Skip) => Ok(Some(reviewer)),
        Some(StockDecision::Deduct) => Ok(None),
    })
}

/// Takes what a tender takes before it reaches the stock levels, in its
/// order (retail's TX-6: till session, sale, till, then the levels last), so a
/// check of the counts that locks levels never waits for the till while a
/// tender holds the till and waits for those levels. `session` too when the
/// caller has not locked the till session yet.
async fn lock_till_for_stock(
    tx: &mut CommandTx<Retail>,
    till_id: Uuid,
    session: bool,
) -> Result<(), sqlx::Error> {
    if session {
        tx.execute(
            sqlx::query(
                "SELECT 1 FROM retail.till_sessions \
                 WHERE till_id = $1 AND state = 'open' FOR SHARE",
            )
            .bind(till_id),
        )
        .await?;
    }
    tx.execute(sqlx::query("SELECT 1 FROM retail.tills WHERE id = $1 FOR UPDATE").bind(till_id))
        .await?;
    Ok(())
}

/// The distinct products of a held sale's lines.
fn held_products(lines: &Value) -> Result<Vec<Uuid>, sqlx::Error> {
    let mut products: Vec<Uuid> = lines
        .as_array()
        .ok_or_else(|| sqlx::Error::Protocol("held lines are not a list".into()))?
        .iter()
        .map(|l| l["product_id"].as_str().and_then(|p| p.parse().ok()))
        .collect::<Option<_>>()
        .ok_or_else(|| sqlx::Error::Protocol("a held line is malformed".into()))?;
    products.sort();
    products.dedup();
    Ok(products)
}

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
/// cashier's, or it began after the sale was made). A sale that names the
/// till session it was made in (slice 2f) goes on that one or waits; when
/// that isn't a session of this till whose time fits, nobody is taken to have
/// made it (`made_by_unverified`). The answer is `{"status": "held_for_review",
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
    canonical.push_str(&session_named(sale.till_session_id));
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
                // Retail's lifecycle only (POS-26).
                if let Some(refusal) = require_product(tx, Product::Retail).await? {
                    return Ok(refusal);
                }
                // One reference names one sale of one device, and two syncs
                // of the same device may arrive together: serialize them
                // before either table is read, until commit.
                lock_device_references(tx, device_id).await?;
                let too_old = match check_offline_sale(sale.sale_id, sale.made_at_ms, clock_ms) {
                    Ok(()) => false,
                    Err(OfflineRefusal::SaleTooOld) => true,
                    Err(e) => return refuse(e.code()),
                };

                let MadeIn {
                    session: open_session,
                    named,
                    unverified,
                } = made_in(
                    tx,
                    device_till,
                    user_id,
                    sale.made_at_ms,
                    sale.till_session_id,
                )
                .await?;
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
                // A count recorded after the sale was made may already hold
                // it: a person decides, so it is held, not guessed at.
                let mut products: Vec<Uuid> = sale.lines.iter().map(|l| l.product_id).collect();
                products.sort();
                products.dedup();
                lock_till_for_stock(tx, device_till, false).await?;
                let unclear = count_unclear(tx, device_till, &products, sale.made_at_ms).await?;
                let reasons: Vec<&str> = REASON_ORDER
                    .into_iter()
                    .filter(|r| match *r {
                        "too_old" => too_old,
                        "price_changed" => price_changed,
                        "product_inactive" => inactive,
                        "sale_exists" => exists,
                        "stock_count_unclear" => unclear,
                        "made_by_unverified" => unverified,
                        _ => open_session.is_none() && !unverified,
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
                              currency, lines, payable_minor, cash_received_minor, change_minor, \
                              till_session_ref) \
                             VALUES ($1, $2, $3, $4, $5, $6, $7, \
                                     to_timestamp($8::double precision / 1000.0), \
                                     clock_timestamp(), $9, $10, $11, $12, $13, $14, $15)",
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
                    Tendering {
                        split_enabled: false,
                        user_id,
                        action: "sync_sale",
                        stock_skip_by: None,
                    },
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

/// The audit reason of a review by the member who synced the sale.
pub(super) const SELF_REVIEWED: &str = "self-reviewed: sole active member";

/// Whether the organization has exactly one active member, who then reviews
/// their own held sales (decided by Mwapsam 27 Dec 2026): with a second
/// active member, nobody reviews a sale they synced (R7).
pub(super) async fn sole_active_member(tx: &mut CommandTx<Retail>) -> Result<bool, sqlx::Error> {
    let members: i64 = tx
        .fetch_scalar(sqlx::query_scalar(
            "SELECT count(DISTINCT user_id) FROM organization.member_permissions_v1 \
             WHERE membership_status = 'active'",
        ))
        .await?;
    Ok(members == 1)
}

/// The audit reason of a sale dropped by one who may have made it.
const MAY_HAVE_MADE: &str =
    "the reviewer may have made this sale; nobody else here could review it";

/// Whether `reviewer` may drop a held sale (reject it, or call it a
/// duplicate), which leaves its cash expected in no drawer, and the audit
/// reason if that needs saying. One who may have made it drops it only when
/// no other active member with `sync.review` could, someone who may have made
/// it too not counted (`self_review` otherwise), so a two-person business
/// isn't stuck (Mwapsam, review of 1 Jan 2027). Unlike [`maker_of`], it says
/// nothing about who made the sale. `self_reviewed`: the only active member
/// reviews what they uploaded.
pub(super) async fn dropped_by(
    tx: &mut CommandTx<Retail>,
    possible: &[Uuid],
    presumed: Option<Uuid>,
    reviewer: Uuid,
    self_reviewed: bool,
) -> Result<Result<Option<&'static str>, &'static str>, sqlx::Error> {
    if self_reviewed {
        return Ok(Ok(Some(SELF_REVIEWED)));
    }
    if an_owner_decides(tx, &taken_to_be(possible, presumed), possible, reviewer).await? {
        return Ok(Err("owner_required"));
    }
    if !possible.contains(&reviewer) {
        return Ok(Ok(None));
    }
    let another: bool = tx
        .fetch_scalar(
            sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM organization.member_permissions_v1 \
                 WHERE permission_code = $1 AND membership_status = 'active' \
                   AND user_id <> ALL ($2))",
            )
            .bind(REVIEW)
            .bind(possible),
        )
        .await?;
    Ok(if another {
        Err("self_review")
    } else {
        Ok(Some(MAY_HAVE_MADE))
    })
}

/// Whose sale it may be before a reviewer says: the `presumed` maker's, or
/// any of the `possible` ones' when nobody is presumed.
fn taken_to_be(possible: &[Uuid], presumed: Option<Uuid>) -> Vec<Uuid> {
    presumed.map_or_else(|| possible.to_vec(), |maker| vec![maker])
}

/// Takes the transaction-scoped lock of a device's provisional references:
/// every path that creates or accepts one takes it before reading either
/// `offline_sales` or `held_sales`, and keeps it until commit.
pub(super) async fn lock_device_references(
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
    currency: String,
    till_session_ref: Option<Uuid>,
    possible_makers: Vec<Uuid>,
    maker: Option<Uuid>,
}

const HELD: &str = concat!(
    "SELECT h.status, h.till_id, h.device_ref, h.synced_by_user_id, h.cashier_session_ref, \
            h.provisional_ref, (extract(epoch FROM h.made_at) * 1000)::bigint AS made_at_ms, \
            h.reasons, h.lines, h.payable_minor, h.cash_received_minor, h.change_minor, \
            h.currency::text AS currency, h.till_session_ref, ",
    possible_makers!(),
    " AS possible_makers, ",
    presumed_maker!(),
    " AS maker FROM retail.held_sales h WHERE h.sale_id = $1 FOR UPDATE OF h"
);

/// Who may have made the held sale of row `h`, as an array of user ids: who
/// uploaded it, and whoever had its till open when its device says it was
/// made, give or take 10 minutes for a device's clock; if nobody had, or the
/// session it named didn't check out (its clock may be far out), whoever had
/// the till open last before and first after.
macro_rules! possible_makers {
    () => {
        "ARRAY(SELECT DISTINCT m.who FROM ( \
           SELECT h.synced_by_user_id AS who \
           UNION ALL \
           SELECT s.opened_by_user_id FROM retail.till_sessions s \
           WHERE s.till_id = h.till_id AND s.opened_at <= h.made_at + interval '10 minutes' \
             AND (s.closed_at IS NULL OR s.closed_at >= h.made_at - interval '10 minutes') \
           UNION ALL \
           SELECT n.who FROM ( \
             (SELECT s.opened_by_user_id AS who FROM retail.till_sessions s \
              WHERE s.till_id = h.till_id AND s.closed_at < h.made_at \
              ORDER BY s.closed_at DESC LIMIT 1) \
             UNION ALL \
             (SELECT s.opened_by_user_id FROM retail.till_sessions s \
              WHERE s.till_id = h.till_id AND s.opened_at > h.made_at \
              ORDER BY s.opened_at LIMIT 1)) n \
           WHERE 'made_by_unverified' = ANY (h.reasons) \
              OR NOT EXISTS (SELECT 1 FROM retail.till_sessions s \
                             WHERE s.till_id = h.till_id AND s.opened_at <= h.made_at \
                               AND (s.closed_at IS NULL OR s.closed_at >= h.made_at)) \
         ) m ORDER BY m.who)"
    };
}
pub(super) use possible_makers;

/// Who the held sale of row `h` is taken to be made by unless a reviewer says
/// otherwise, or null when one must say: the opener of the session it was
/// made in, or (an app that names none) the only one who may have made it. A
/// sale whose session didn't check out is nobody's.
macro_rules! presumed_maker {
    () => {
        concat!(
            "(SELECT CASE WHEN h.till_session_ref IS NOT NULL THEN \
                 (SELECT s.opened_by_user_id FROM retail.till_sessions s \
                  WHERE s.id = h.till_session_ref) \
               WHEN 'made_by_unverified' = ANY (h.reasons) THEN NULL \
               WHEN cardinality(p.makers) = 1 THEN p.makers[1] END \
              FROM (SELECT ",
            possible_makers!(),
            " AS makers) p)"
        )
    };
}
pub(super) use presumed_maker;

/// The branch a sale of `maker` was made in at `till` at `made`: that of the
/// `session` it names, if that is the maker's; else of the maker's own session
/// then (the last begun before the sale, else their first after), or of
/// anyone's if they never had one there. Each is an SQL expression.
macro_rules! made_in_branch {
    ($till:literal, $maker:literal, $made:literal, $session:literal) => {
        concat!(
            "(SELECT s.branch_ref FROM retail.till_sessions s \
              CROSS JOIN (SELECT ",
            $made,
            " AS made) at WHERE s.till_id = ",
            $till,
            " ORDER BY s.opened_by_user_id = ",
            $maker,
            " DESC, s.id IS NOT DISTINCT FROM ",
            $session,
            " DESC, s.opened_at <= at.made DESC, \
              CASE WHEN s.opened_at <= at.made THEN at.made - s.opened_at \
                   ELSE s.opened_at - at.made END LIMIT 1)"
        )
    };
}
pub(super) use made_in_branch;

/// Whether a held sale of `$table` could still go on the open till session $1
/// and nobody else's: it is its opener's, of its till and its branch.
macro_rules! own_sale_waits {
    ($table:literal) => {
        concat!(
            "EXISTS (SELECT 1 FROM retail.till_sessions t JOIN ",
            $table,
            " h ON h.till_id = t.till_id AND h.status = 'held' \
              WHERE t.id = $1 AND t.opened_by_user_id = ",
            presumed_maker!(),
            " AND t.branch_ref = ",
            made_in_branch!(
                "t.till_id",
                "t.opened_by_user_id",
                "h.made_at",
                "h.till_session_ref"
            ),
            ")"
        )
    };
}

/// Whether the cashier who opened `session` has an offline sale waiting for
/// review that could still go on it, Retail's or Transit's. Another cashier's,
/// one whose maker is unclear, and one from a branch the till has left don't
/// count (Mwapsam, 1 Jan 2027). The caller holds the session's lock, which an
/// upload shares until it commits.
pub(super) async fn own_sales_wait(
    tx: &mut CommandTx<Retail>,
    session: Uuid,
) -> Result<bool, sqlx::Error> {
    tx.fetch_scalar(
        sqlx::query_scalar(concat!(
            "SELECT ",
            own_sale_waits!("retail.held_sales"),
            " OR ",
            own_sale_waits!("retail.transit_held_ticket_sales")
        ))
        .bind(session),
    )
    .await
}

/// The rejected sales of `$table` made in till session $1, or that may have
/// been when the sale names no session that checks out. `$2`: whether to show
/// what they came to.
macro_rules! rejected_in {
    ($table:literal, $kind:literal, $resolution:literal) => {
        concat!(
            "SELECT h.sale_id, json_build_object('sale_id', h.sale_id, 'kind', '",
            $kind,
            "', 'provisional_reference', h.provisional_ref, \
               'made_at_ms', (extract(epoch FROM h.made_at) * 1000)::bigint, \
               'currency', h.currency, \
               'payable_minor', CASE WHEN $2 THEN h.payable_minor END, \
               'reject_reason', h.reject_reason, 'resolution', ",
            $resolution,
            ")::text AS shown \
             FROM ",
            $table,
            " h JOIN retail.till_sessions s ON s.till_id = h.till_id \
             WHERE s.id = $1 AND h.status = 'rejected' \
               AND (h.till_session_ref = s.id \
                    OR (h.till_session_ref IS NULL AND h.made_at >= s.opened_at \
                        AND (s.closed_at IS NULL OR h.made_at <= s.closed_at)))"
        )
    };
}

/// The rejected offline sales of `session`, Retail's and Transit's, newest
/// first, named at its cash-up. `amounts`: whether the caller may see what
/// they came to, as for the variance.
pub(super) async fn rejected_in(
    tx: &mut CommandTx<Retail>,
    session: Uuid,
    amounts: bool,
) -> Result<Vec<Value>, sqlx::Error> {
    let rows: Vec<(Uuid, String)> = tx
        .fetch_all(
            sqlx::query_as(concat!(
                rejected_in!("retail.held_sales", "sale", "h.resolution"),
                " UNION ALL ",
                rejected_in!(
                    "retail.transit_held_ticket_sales",
                    "ticket_sale",
                    "NULL::text"
                ),
                " ORDER BY 1 DESC"
            ))
            .bind(session)
            .bind(amounts),
        )
        .await?;
    rows.iter()
        .map(|(_, text)| serde_json::from_str(text).map_err(|e| sqlx::Error::Decode(Box::new(e))))
        .collect()
}

/// Where a synced sale was made.
pub(super) struct MadeIn {
    /// The till's open session and its currency, when the sale goes on it.
    pub session: Option<(Uuid, Currency)>,
    /// The session the sale names, once checked: its opener made the sale.
    pub named: Option<Uuid>,
    /// It names one that doesn't check out.
    pub unverified: bool,
}

/// Checks the till session a synced sale goes on (V17; slice 2f). A sale that
/// names its session must be made within it, give or take 10 minutes for the
/// device's clock, at this till; it goes on that one if it is open and the
/// uploader's own. One that names none goes on the uploader's open session
/// if that began before the sale was made; any other sale belongs to an
/// earlier session or another cashier's. Shares the lock of the till's live
/// session, and of the one named, so neither closes meanwhile.
pub(super) async fn made_in(
    tx: &mut CommandTx<Retail>,
    till: Uuid,
    uploader: Uuid,
    made_at_ms: i64,
    named: Option<Uuid>,
) -> Result<MadeIn, sqlx::Error> {
    let sessions: Vec<(Uuid, String, Uuid, String, bool, bool)> = tx
        .fetch_all(
            sqlx::query_as(
                "SELECT s.id, s.state, s.opened_by_user_id, s.currency::text, \
                        (extract(epoch FROM s.opened_at) * 1000)::bigint <= $2, \
                        s.opened_at <= at.made + interval '10 minutes' \
                          AND (s.closed_at IS NULL \
                               OR s.closed_at >= at.made - interval '10 minutes') \
                 FROM retail.till_sessions s \
                 CROSS JOIN (SELECT to_timestamp($2::double precision / 1000.0) AS made) at \
                 WHERE s.till_id = $1 AND (s.state IN ('open', 'counting') OR s.id = $3) \
                 ORDER BY s.id FOR SHARE OF s",
            )
            .bind(till)
            .bind(made_at_ms)
            .bind(named),
        )
        .await?;
    let found = sessions.into_iter().find(|s| match named {
        Some(named) => s.0 == named && s.5,
        None => s.1 != "closed" && s.4,
    });
    let session = match &found {
        Some((id, state, opener, currency_code, ..)) if state == "open" && *opener == uploader => {
            Some((*id, currency(currency_code)?))
        }
        _ => None,
    };
    Ok(MadeIn {
        session,
        named: named.filter(|_| found.is_some()),
        unverified: named.is_some() && found.is_none(),
    })
}

/// The session a sale names, as its command fingerprint takes it; nothing
/// when it names none, so a sale stored before still matches its retry.
pub(super) fn session_named(session: Option<Uuid>) -> String {
    session.map_or_else(String::new, |id| format!("\nsession={id}"))
}

/// Who made a held sale, out of its `possible` makers, so that one cashier's
/// cash never lands on another's (Mwapsam, 1 Jan 2027): the one the reviewer
/// names, or else the `presumed` one ([`presumed_maker`]). Who uploaded it,
/// and the device's clock, are never enough alone. Refusals: `self_review` (the reviewer may
/// have made it, so they don't say who did, unless they are the only active
/// member), `maker_unclear` (nobody presumed, none named),
/// `not_a_possible_maker`, and `owner_required` ([`an_owner_decides`]) for the
/// one named and for whoever it was taken to be made by: naming a cashier
/// doesn't take a Manager's sale past the Owner (review of PR 35).
pub(super) async fn maker_of(
    tx: &mut CommandTx<Retail>,
    possible: &[Uuid],
    presumed: Option<Uuid>,
    named: Option<Uuid>,
    reviewer: Uuid,
) -> Result<Result<Uuid, &'static str>, sqlx::Error> {
    if possible.contains(&reviewer) && !sole_active_member(tx).await? {
        return Ok(Err("self_review"));
    }
    let maker = match named {
        None => presumed.ok_or("maker_unclear"),
        Some(named) if possible.contains(&named) => Ok(named),
        Some(_) => Err("not_a_possible_maker"),
    };
    if let Ok(maker) = maker {
        let mut makers = taken_to_be(possible, presumed);
        makers.push(maker);
        if an_owner_decides(tx, &makers, possible, reviewer).await? {
            return Ok(Err("owner_required"));
        }
    }
    Ok(maker)
}

/// Whether the decision is an Owner's and `reviewer` isn't one: one of
/// `makers`, other than them, is a Manager, whose own sale another Manager
/// doesn't decide (slice 2f). Not when no active Owner is free to (each may
/// have made it too), so nothing waits for somebody who can't come.
async fn an_owner_decides(
    tx: &mut CommandTx<Retail>,
    makers: &[Uuid],
    possible: &[Uuid],
    reviewer: Uuid,
) -> Result<bool, sqlx::Error> {
    tx.fetch_scalar(
        sqlx::query_scalar(
            "SELECT NOT EXISTS (SELECT 1 FROM organization.member_permissions_v1 \
                                WHERE user_id = $3 AND role_code = 'owner') \
                AND EXISTS (SELECT 1 FROM organization.member_permissions_v1 \
                            WHERE user_id = ANY ($1) AND user_id <> $3 \
                              AND role_code = 'manager') \
                AND EXISTS (SELECT 1 FROM organization.member_permissions_v1 \
                            WHERE role_code = 'owner' AND membership_status = 'active' \
                              AND user_id <> ALL ($2))",
        )
        .bind(makers)
        .bind(possible)
        .bind(reviewer),
    )
    .await
}

/// The till's open session and its currency, if the sale's maker opened it,
/// in the branch the till was in when they made the sale: the only one its
/// cash and goods may go on ([`made_in_branch`]; `named` is the session the
/// sale names). Refusals: `session_closed` (none is open),
/// `session_not_makers`, `till_in_another_branch` (the till was moved since).
pub(super) async fn makers_session(
    tx: &mut CommandTx<Retail>,
    till: Uuid,
    maker: Uuid,
    made_at_ms: i64,
    named: Option<Uuid>,
) -> Result<Result<(Uuid, String), &'static str>, sqlx::Error> {
    let open: Option<(Uuid, String, Uuid, Uuid)> = tx
        .fetch_optional(
            sqlx::query_as(
                "SELECT id, currency::text, opened_by_user_id, branch_ref \
                 FROM retail.till_sessions \
                 WHERE till_id = $1 AND state = 'open' FOR SHARE",
            )
            .bind(till),
        )
        .await?;
    let (id, currency, branch) = match open {
        None => return Ok(Err("session_closed")),
        Some((_, _, opener, _)) if opener != maker => return Ok(Err("session_not_makers")),
        Some((id, currency, _, branch)) => (id, currency, branch),
    };
    // The open session is one of them, so there is always a row.
    let made_in: Uuid = tx
        .fetch_scalar(
            sqlx::query_scalar(concat!(
                "SELECT ",
                made_in_branch!(
                    "$1",
                    "$2",
                    "to_timestamp($3::double precision / 1000)",
                    "$4::uuid"
                )
            ))
            .bind(till)
            .bind(maker)
            .bind(made_at_ms)
            .bind(named),
        )
        .await?;
    if made_in != branch {
        return Ok(Err("till_in_another_branch"));
    }
    Ok(Ok((id, currency)))
}

/// A review's audit reason: reviewed by the member who uploaded or made the
/// sale, and whom the reviewer named as its maker, if they had to.
pub(super) fn review_reason(self_reviewed: bool, named: Option<Uuid>) -> Option<String> {
    let named = named.map(|maker| format!("made by {maker}, as the reviewer says"));
    match (self_reviewed, named) {
        (false, named) => named,
        (true, None) => Some(SELF_REVIEWED.into()),
        (true, Some(named)) => Some(format!("{SELF_REVIEWED}; {named}")),
    }
}

/// Makes the held sale a completed sale under `sale_id`, on `session`, its
/// maker's ([`makers_session`]): the device's prices, its cash figures, the reasons it waited for
/// review kept as flags (not `sale_exists`: that is why it needed a person).
/// A refusal (a product gone) rolls the caller back.
async fn make_sale_from_held(
    tx: &mut CommandTx<Retail>,
    held: &Held,
    (maker, (session_id, session_currency)): (Uuid, (Uuid, String)),
    sale_id: Uuid,
    action: &'static str,
    stock_skip_by: Option<Uuid>,
) -> Result<Decision, sqlx::Error> {
    let flags: Vec<String> = held
        .reasons
        .iter()
        .filter(|r| r.as_str() != "sale_exists")
        .cloned()
        .collect();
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
        user_id: maker,
        device_id: held.device_ref,
        cashier_session: held.cashier_session_ref,
        currency: session_currency,
    };
    if let Err(code) = insert_sale(tx, context, priced, None, Some(held.made_at_ms)).await? {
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
        &flags,
    )
    .await?;
    apply_tender(
        tx,
        sale_id,
        locked,
        intent,
        Tendering {
            split_enabled: false,
            user_id: maker,
            action,
            stock_skip_by,
        },
    )
    .await
}

/// `accept_held_sale` (POS-22; V17): permission `sync.review` (Owner,
/// Manager), sensitive, keyed by the caller's `Idempotency-Key`. The held
/// sale becomes a sale **at the prices the device charged** and its cash
/// figures, as made by its maker ([`maker_of`]), completed with
/// a receipt, and its reasons are kept as its `review_flags`. Its cash goes
/// on the till's open session, only if that cashier opened it
/// (`session_not_makers`), in the branch the till was in then
/// (`till_in_another_branch`). When more than one cashier may have made it, the
/// reviewer names which (`made_by`; `maker_unclear`, `not_a_possible_maker`),
/// which the audit keeps. Stored refusals: `held_sale_not_found`
/// (also another organization's), `held_sale_not_open` (already accepted or
/// rejected), `self_review` (the member who synced it, unless the only active
/// member), `session_closed` (the
/// till has no open session: open one, then accept) and
/// `stock_decision_required`: a product it sells was counted (an opening
/// count recorded) after the sale was made, so the reviewer says whether the
/// count already holds it (`Skip`: its units are not taken out again, and
/// the reviewer is kept in `stock_skips`) or not (`Deduct`). Send the
/// decision with a new `Idempotency-Key`. Audited.
///
/// The reviewer decides on their own phone, with a step-up for this command
/// and key (`step_up_required`), or at a till with their PIN ([`Decider`]; slice
/// 2f). A Manager's own sale is an Owner's to decide (`owner_required`).
pub async fn accept_held_sale(
    pool: &PgPool,
    decider: impl Into<Decider<'_>>,
    key: IdempotencyKey,
    correlation_id: &str,
    sale_id: Uuid,
    stock: Option<StockDecision>,
    made_by: Option<Uuid>,
) -> Result<Completed, CommandError> {
    let decider = decider.into();
    let canonical = format!(
        "{sale_id}{}{}",
        decisions(stock, made_by),
        decider.fingerprint()
    );
    let command = Command::new(
        "accept_held_sale",
        key,
        Fingerprint::new(1, canonical.as_bytes()),
        correlation_id,
    )
    .sensitive()
    .target("held_sale", sale_id);
    let reviewer = decider.user_id();
    decider
        .run(pool, REVIEW, command, move |tx: &mut CommandTx<Retail>| {
            Box::pin(async move {
                // Retail's lifecycle only (POS-26).
                if let Some(refusal) = require_product(tx, Product::Retail).await? {
                    return Ok(refusal);
                }
                let held: Option<Held> = tx
                    .fetch_optional(sqlx::query_as(HELD).bind(sale_id))
                    .await?;
                let Some(held) = held else {
                    return refuse("held_sale_not_found");
                };
                if held.status != "held" {
                    return refuse("held_sale_not_open");
                }
                let self_reviewed = held.synced_by_user_id == reviewer;
                if self_reviewed && !sole_active_member(tx).await? {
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
                let session = match found {
                    Ok(session) => session,
                    Err(code) => return refuse(code),
                };
                let skip_by = match stock_choice(tx, &held, stock, reviewer).await? {
                    Ok(skip_by) => skip_by,
                    Err(code) => return refuse(code),
                };
                let made = (maker, session);
                let decided =
                    make_sale_from_held(tx, &held, made, sale_id, "accept_held_sale", skip_by)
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
                    audit: match review_reason(self_reviewed, made_by) {
                        Some(reason) => audit.reason(reason),
                        None => audit,
                    },
                    events,
                })
            })
        })
        .await
}

/// `reject_held_sale` (POS-22; V17): permission `sync.review`, sensitive,
/// with a reason of 1 to 200 characters (`reason_required`,
/// `reason_too_long`, `reason_invalid`, refused before the transaction). The
/// held sale stays as a record with who rejected it, when and why, and
/// **never becomes a sale**: no receipt, cash or stock. The printed
/// provisional receipt stays the customer's, so the shop settles it itself.
/// Stored refusals: `held_sale_not_found`, `held_sale_not_open`,
/// `self_review` (who uploaded it, and one who may have made it while someone
/// else could review it: [`dropped_by`]), `owner_required` and
/// `step_up_required` (as for [`accept_held_sale`]). Audited.
pub async fn reject_held_sale(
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
        "reject_held_sale",
        key,
        Fingerprint::new(1, canonical.as_bytes()),
        correlation_id,
    )
    .sensitive()
    .target("held_sale", sale_id);
    let reviewer = decider.user_id();
    decider
        .run(pool, REVIEW, command, move |tx: &mut CommandTx<Retail>| {
            let reason = reason.clone();
            Box::pin(async move {
                // Retail's lifecycle only (POS-26).
                if let Some(refusal) = require_product(tx, Product::Retail).await? {
                    return Ok(refusal);
                }
                let held: Option<Held> = tx
                    .fetch_optional(sqlx::query_as(HELD).bind(sale_id))
                    .await?;
                let Some(held) = held else {
                    return refuse("held_sale_not_found");
                };
                if held.status != "held" {
                    return refuse("held_sale_not_open");
                }
                let self_reviewed = held.synced_by_user_id == reviewer;
                if self_reviewed && !sole_active_member(tx).await? {
                    return refuse("self_review");
                }
                let possible = &held.possible_makers;
                let note =
                    match dropped_by(tx, possible, held.maker, reviewer, self_reviewed).await? {
                        Ok(note) => note,
                        Err(code) => return refuse(code),
                    };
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
                    audit: match note {
                        Some(note) => {
                            Audit::new("reject_held_sale", "held_sale", sale_id).reason(note.into())
                        }
                        None => Audit::new("reject_held_sale", "held_sale", sale_id),
                    },
                    events: vec![],
                })
            })
        })
        .await
}

/// A review's optional decisions as its command fingerprint takes them;
/// nothing when there are none, so keys stored before still match.
pub(super) fn decisions(stock: Option<StockDecision>, made_by: Option<Uuid>) -> String {
    let mut text = String::new();
    if let Some(stock) = stock {
        text.push_str(&format!("\nstock={}", stock.word()));
    }
    if let Some(maker) = made_by {
        text.push_str(&format!("\nmade_by={maker}"));
    }
    text
}

/// What a reviewer asks of [`resolve_held_sale`]: how, why, and (when a stock
/// count came after the sale) what to do about stock.
#[derive(Debug, Clone, Copy)]
pub struct Resolve<'a> {
    pub resolution: Resolution,
    pub reason: &'a str,
    pub stock: Option<StockDecision>,
    /// Who made the sale, when that isn't clear (`maker_unclear`).
    pub made_by: Option<Uuid>,
}

/// How a reviewer resolves a held sale whose id an online sale already uses
/// (`sale_exists`; V17, decided by Mwapsam 26 Dec 2026).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Resolution {
    /// The online sale is the same, paid transaction: close the hold, record
    /// nothing twice.
    Duplicate,
    /// The online sale is the same transaction and still open: complete it
    /// with the device's cash.
    Reconcile,
    /// A different transaction: accept the held sale under a new sale id.
    NewSale,
}

impl Resolution {
    /// The request's word for it.
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "duplicate" => Some(Self::Duplicate),
            "reconcile" => Some(Self::Reconcile),
            "new_sale" => Some(Self::NewSale),
            _ => None,
        }
    }

    /// The word stored with the decision and returned.
    fn recorded(self) -> &'static str {
        match self {
            Self::Duplicate => "duplicate",
            Self::Reconcile => "reconciled",
            Self::NewSale => "new_sale",
        }
    }

    fn requested(self) -> &'static str {
        match self {
            Self::Duplicate => "duplicate",
            Self::Reconcile => "reconcile",
            Self::NewSale => "new_sale",
        }
    }
}

/// Whether the online sale is the held sale's transaction: the same products
/// and quantities and the same total. Prices alone are not compared; the
/// total covers them.
async fn same_transaction(
    tx: &mut CommandTx<Retail>,
    sale_id: Uuid,
    held: &Held,
    online_payable: Money,
) -> Result<bool, sqlx::Error> {
    if online_payable.amount_minor() != held.payable_minor
        || online_payable.currency().as_str() != held.currency.trim()
    {
        return Ok(false);
    }
    let online: Vec<(Uuid, i64)> = tx
        .fetch_all(
            sqlx::query_as(
                "SELECT product_ref, sum(quantity)::bigint FROM retail.sale_lines \
                 WHERE sale_id = $1 GROUP BY product_ref ORDER BY product_ref",
            )
            .bind(sale_id),
        )
        .await?;
    let mut device: std::collections::BTreeMap<Uuid, i64> = std::collections::BTreeMap::new();
    for line in held
        .lines
        .as_array()
        .ok_or_else(|| sqlx::Error::Protocol("held lines are not a list".into()))?
    {
        let product: Uuid = line["product_id"]
            .as_str()
            .and_then(|p| p.parse().ok())
            .ok_or_else(|| sqlx::Error::Protocol("a held line is malformed".into()))?;
        let quantity = line["quantity"]
            .as_i64()
            .ok_or_else(|| sqlx::Error::Protocol("a held line is malformed".into()))?;
        *device.entry(product).or_default() += quantity;
    }
    Ok(online == device.into_iter().collect::<Vec<_>>())
}

/// `resolve_held_sale` (POS-22; V17): permission `sync.review`, sensitive,
/// keyed by the caller's `Idempotency-Key`, with a reason of 1 to 200
/// characters (`reason_required`, `reason_too_long`, `reason_invalid`,
/// refused before the transaction). It decides a held sale whose reasons
/// include `sale_exists`, once, by a reviewer who did not sync it:
///
/// - `Duplicate`: the existing sale is completed and is the same transaction;
///   the hold is closed (status `rejected`, with the reason) and nothing is
///   recorded twice.
/// - `Reconcile`: the existing sale is open and is the same transaction; it is
///   completed with the device's cash and linked to its provisional
///   reference. Payment and stock are recorded once, by this.
/// - `NewSale`: a different transaction; the held sale is accepted as a sale
///   under a **new id the server issues**, at the price the device charged,
///   on its maker's open session, as for an accepted one. The held record keeps the original id and
///   provisional reference, and the existing sale is left as it is.
///
/// No path voids or changes a paid sale. Stored refusals:
/// `held_sale_not_found`, `held_sale_not_open`, `self_review`,
/// `not_a_collision` (it was held for other reasons: accept or reject it),
/// `not_same_transaction` (`Reconcile`: also a sale of another till), `existing_sale_not_completed` (`Duplicate`),
/// `existing_sale_not_open` (`Reconcile`), `session_closed` (`NewSale`: open a
/// session first), `session_not_makers` (both: another cashier's session would
/// take the cash), `till_in_another_branch` (`NewSale`), `maker_unclear`, `not_a_possible_maker` (both, as for
/// [`accept_held_sale`]), `stock_decision_required` (`Reconcile`, `NewSale`: a count came
/// after the sale; see [`accept_held_sale`]). Two reviewers at once: the second sees
/// `held_sale_not_open`. `owner_required` and `step_up_required` are as for
/// [`accept_held_sale`]. Audited.
pub async fn resolve_held_sale(
    pool: &PgPool,
    decider: impl Into<Decider<'_>>,
    key: IdempotencyKey,
    correlation_id: &str,
    sale_id: Uuid,
    resolve: Resolve<'_>,
) -> Result<Completed, CommandError> {
    let Resolve {
        resolution,
        reason,
        stock,
        made_by,
    } = resolve;
    let reason = void_reason(reason).map_err(|e| CommandError::Refused(e.code()))?;
    let decider = decider.into();
    let canonical = format!(
        "{sale_id}\n{}\n{reason}{}{}",
        resolution.requested(),
        decisions(stock, made_by),
        decider.fingerprint()
    );
    let command = Command::new(
        "resolve_held_sale",
        key,
        Fingerprint::new(1, canonical.as_bytes()),
        correlation_id,
    )
    .sensitive()
    .target("held_sale", sale_id);
    let reviewer = decider.user_id();
    decider
        .run(pool, REVIEW, command, move |tx: &mut CommandTx<Retail>| {
            let reason = reason.clone();
            Box::pin(async move {
                // Retail's lifecycle only (POS-26).
                if let Some(refusal) = require_product(tx, Product::Retail).await? {
                    return Ok(refusal);
                }
                let held: Option<Held> = tx
                    .fetch_optional(sqlx::query_as(HELD).bind(sale_id))
                    .await?;
                let Some(held) = held else {
                    return refuse("held_sale_not_found");
                };
                if held.status != "held" {
                    return refuse("held_sale_not_open");
                }
                let self_reviewed = held.synced_by_user_id == reviewer;
                if self_reviewed && !sole_active_member(tx).await? {
                    return refuse("self_review");
                }
                if !held.reasons.iter().any(|r| r == "sale_exists") {
                    return refuse("not_a_collision");
                }
                lock_device_references(tx, held.device_ref).await?;
                lock_sale_id(tx, sale_id).await?;
                let Some(existing) = lock_sale(tx, sale_id).await? else {
                    return Err(sqlx::Error::Protocol(
                        "a held collision has no sale under its id".into(),
                    ));
                };

                let mut review = review_reason(self_reviewed, made_by);
                let (made_id, decided_status, reject_reason, mut result, audit, events) =
                    match resolution {
                        Resolution::Duplicate | Resolution::Reconcile => {
                            let wanted = if resolution == Resolution::Duplicate {
                                SaleState::Completed
                            } else {
                                SaleState::Open
                            };
                            if existing.state != wanted {
                                return refuse(if resolution == Resolution::Duplicate {
                                    "existing_sale_not_completed"
                                } else {
                                    "existing_sale_not_open"
                                });
                            }
                            if !same_transaction(tx, sale_id, &held, existing.payable).await? {
                                return refuse("not_same_transaction");
                            }
                            if resolution == Resolution::Duplicate {
                                let possible = &held.possible_makers;
                                let dropped =
                                    dropped_by(tx, possible, held.maker, reviewer, self_reviewed)
                                        .await?;
                                match dropped {
                                    Ok(Some(note)) => review = Some(note.to_owned()),
                                    Ok(None) => {}
                                    Err(code) => return refuse(code),
                                }
                                (
                                    sale_id,
                                    "rejected",
                                    Some(reason.clone()),
                                    json!({
                                        "sale_id": sale_id,
                                        "status": "rejected",
                                        "reject_reason": reason,
                                        "provisional_reference": held.provisional_ref,
                                        "reasons": held.reasons,
                                    }),
                                    Audit::new("resolve_held_sale", "held_sale", sale_id),
                                    vec![],
                                )
                            } else {
                                // One cashier can have two tills open. Another
                                // till's may be in another branch, whose count
                                // and stock aren't the held sale's.
                                if existing.till_id != held.till_id {
                                    return refuse("not_same_transaction");
                                }
                                let possible = &held.possible_makers;
                                let maker =
                                    match maker_of(tx, possible, held.maker, made_by, reviewer)
                                        .await?
                                    {
                                        Ok(maker) => maker,
                                        Err(code) => return refuse(code),
                                    };
                                // The cash goes on the existing sale's session.
                                if existing.opener != maker {
                                    return refuse("session_not_makers");
                                }
                                let currency = existing.payable.currency();
                                let skip_by = match stock_choice(tx, &held, stock, reviewer).await?
                                {
                                    Ok(skip_by) => skip_by,
                                    Err(code) => return refuse(code),
                                };
                                let flags: Vec<String> = held
                                    .reasons
                                    .iter()
                                    .filter(|r| r.as_str() != "sale_exists")
                                    .cloned()
                                    .collect();
                                record_offline(
                                    tx,
                                    sale_id,
                                    held.device_ref,
                                    held.till_id,
                                    &held.provisional_ref,
                                    held.made_at_ms,
                                    &flags,
                                )
                                .await?;
                                let intent = TenderIntent {
                                    payable: Money::new(held.payable_minor, currency),
                                    amount: None,
                                    kind: TenderKind::Cash {
                                        received: Money::new(held.cash_received_minor, currency),
                                        change: Money::new(held.change_minor, currency),
                                    },
                                };
                                let decided = apply_tender(
                                    tx,
                                    sale_id,
                                    existing,
                                    intent,
                                    Tendering {
                                        split_enabled: false,
                                        user_id: maker,
                                        action: "resolve_held_sale",
                                        stock_skip_by: skip_by,
                                    },
                                )
                                .await?;
                                let Decision::Commit { audit, events, .. } = decided else {
                                    return Ok(decided);
                                };
                                (
                                    sale_id,
                                    "accepted",
                                    None,
                                    sale_json(tx, sale_id).await?,
                                    audit,
                                    events,
                                )
                            }
                        }
                        Resolution::NewSale => {
                            let new_sale_id = scanpay_types::new_id();
                            let possible = &held.possible_makers;
                            let maker = match maker_of(tx, possible, held.maker, made_by, reviewer)
                                .await?
                            {
                                Ok(maker) => maker,
                                Err(code) => return refuse(code),
                            };
                            let (till, made_at) = (held.till_id, held.made_at_ms);
                            let found =
                                makers_session(tx, till, maker, made_at, held.till_session_ref)
                                    .await?;
                            let session = match found {
                                Ok(session) => session,
                                Err(code) => return refuse(code),
                            };
                            let skip_by = match stock_choice(tx, &held, stock, reviewer).await? {
                                Ok(skip_by) => skip_by,
                                Err(code) => return refuse(code),
                            };
                            let decided = make_sale_from_held(
                                tx,
                                &held,
                                (maker, session),
                                new_sale_id,
                                "resolve_held_sale",
                                skip_by,
                            )
                            .await?;
                            let Decision::Commit { audit, events, .. } = decided else {
                                return Ok(decided);
                            };
                            (
                                new_sale_id,
                                "accepted",
                                None,
                                sale_json(tx, new_sale_id).await?,
                                audit,
                                events,
                            )
                        }
                    };

                tx.execute(
                    sqlx::query(
                        "UPDATE retail.held_sales SET status = $2, \
                         resolved_by_user_id = $3, resolved_at = clock_timestamp(), \
                         reject_reason = $4, resolution = $5, resolved_sale_id = $6, \
                         version = version + 1 WHERE sale_id = $1",
                    )
                    .bind(sale_id)
                    .bind(decided_status)
                    .bind(reviewer)
                    .bind(reject_reason)
                    .bind(resolution.recorded())
                    .bind(made_id),
                )
                .await?;
                if let Some(object) = result.as_object_mut() {
                    object.insert("resolution".into(), json!(resolution.recorded()));
                    object.insert("original_sale_id".into(), json!(sale_id));
                    object.insert("resolved_sale_id".into(), json!(made_id));
                }
                Ok(Decision::Commit {
                    result,
                    audit: audit.reason(match review {
                        Some(review) => format!("{review}; {reason}"),
                        None => reason,
                    }),
                    events,
                })
            })
        })
        .await
}

/// A page of the review queue.
#[derive(Debug)]
pub struct HeldPage {
    pub held: Vec<Value>,
    pub next_cursor: Option<Uuid>,
}

/// Opens the review queue for `reader`, and the till it is limited to: a
/// member with `sync.review` reads the organization's, a cashier signed in at
/// a till (`sale.create`) that till's, which a manager decides there with
/// their PIN (slice 2f).
pub(super) async fn begin_queue(
    pool: &PgPool,
    reader: &SaleReader<'_>,
) -> Result<(ReadTx<Retail>, Option<Uuid>), CommandError> {
    Ok(match reader {
        SaleReader::Member(signed_in) => {
            let tx = ReadTx::begin_member(pool, signed_in, Some(REVIEW)).await?;
            (tx, None)
        }
        SaleReader::Terminal(cashier) => {
            let tx = ReadTx::begin_pos(pool, cashier, Some(CREATE)).await?;
            (tx, Some(cashier.till_id()))
        }
    })
}

/// `list_held_sales` (POS-22): permission `sync.review`, or a cashier at a
/// till for that till's ([`begin_queue`]). Newest first (by
/// sale id, a UUID v7 made when the sale was), a page at a time, optionally
/// only `held`, `accepted` or `rejected` ones, and optionally only those
/// made under one provisional reference (two devices can print the same
/// one, so more than one can match). Each row has its reasons, its
/// lines at the prices the device charged, the cash figures, who synced it
/// and, once decided, who decided it, when and why.
pub async fn list_held_sales(
    pool: &PgPool,
    reader: SaleReader<'_>,
    status: Option<&str>,
    after: Option<Uuid>,
    limit: u16,
    provisional_reference: Option<&str>,
) -> Result<HeldPage, CommandError> {
    let (mut tx, till) = begin_queue(pool, &reader).await?;
    let rows: Vec<(Uuid, String)> = tx
        .fetch_all(
            sqlx::query_as(
                concat!("SELECT h.sale_id, json_build_object( \
                   'possible_maker_user_ids', CASE WHEN h.status = 'held' THEN \
                     to_json(", possible_makers!(), ") ELSE '[]'::json END, \
                   'maker_user_id', CASE WHEN h.status = 'held' THEN ", presumed_maker!(), " END, \
                   'till_session_id', h.till_session_ref, \
                   'sale_id', h.sale_id, 'status', h.status, 'reasons', h.reasons, \
                   'provisional_reference', h.provisional_ref, \
                   'made_at_ms', (extract(epoch FROM h.made_at) * 1000)::bigint, \
                   'held_at', to_char(h.held_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'), \
                   'synced_by_user_id', h.synced_by_user_id, 'till_id', h.till_id, \
                   'currency', h.currency, 'payable_minor', h.payable_minor, \
                   'cash_received_minor', h.cash_received_minor, 'change_minor', h.change_minor, \
                   'lines', h.lines, 'resolved_by_user_id', h.resolved_by_user_id, \
                   'resolved_at', to_char(h.resolved_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'), \
                   'reject_reason', h.reject_reason, \
                   'resolution', h.resolution, 'resolved_sale_id', h.resolved_sale_id)::text \
                 FROM retail.held_sales h \
                 WHERE ($1::text IS NULL OR h.status = $1) \
                   AND ($2::uuid IS NULL OR h.sale_id < $2) \
                   AND ($4::text IS NULL OR h.provisional_ref = $4) \
                   AND ($5::uuid IS NULL OR h.till_id = $5) \
                 ORDER BY h.sale_id DESC LIMIT $3"),
            )
            .bind(status)
            .bind(after)
            .bind(i64::from(limit) + 1)
            .bind(provisional_reference)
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
