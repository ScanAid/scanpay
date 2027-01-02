//! Cash sales (04 §8.4; POS-02 to POS-06; CR-V20; V25): a sale is created
//! open with its lines, then completed by the tender that covers it, which
//! issues its receipt number (earlier tenders leave it open: POS-20), or
//! voided while open with a reason. POS commands, through
//! `CommandTx::run_pos`, so the cashier session and device are checked inside
//! each transaction.
//!
//! Lock order (04 §8.4, retail's TX-6): till session, then sale, then till.
//! Creating locks the till session `FOR SHARE`; tendering and voiding lock it
//! `FOR SHARE`, then the sale `FOR UPDATE`, and only then check its state, so
//! a racing tender and void have one winner; the completing tender then locks
//! the till for its receipt counter and, last, the stock levels of what it
//! sold (POS-13). An offline sale that is synced or accepted takes the same
//! order: its till session, then the till, and only then looks at the counts
//! (`stock::count_unclear`), which lock the levels. Closing a till session locks it
//! `FOR UPDATE`, so it waits for all of them.

use scanpay_tx::{
    Audit, Cashier, Command, CommandError, CommandTx, Completed, Decision, Event, Fingerprint,
    ReadTx, SignedIn, domain::Retail,
};
use scanpay_types::{Currency, IdempotencyKey, Money, new_id};
use serde_json::{Value, json};
use sqlx::PgPool;

use super::organization_product::require_product;
use scanpay_types::Product;
use uuid::Uuid;

use super::{
    decider::{Decider, disconnected_till},
    receipt_shop::issue_receipt_number,
    refund::refunded_minor,
    stock::take_out_sold,
    till_session::EXPECTED_CASH,
};
use crate::domain::sale::{
    Balance, ClientFigures, SaleLine, SaleState, TenderIntent, TenderKind, check_lines,
    check_sale_id, payable, settle_tender, void, void_reason,
};
use crate::domain::tax::{self, TaxRate};

/// DEC-31: Owner, Manager and Cashier submit and tender sales.
const CREATE: &str = "sale.create";
/// The gate for a void; the void itself then needs `sale.void`, or
/// `sale.void_own` for one's own sale (checked in the transaction).
const OPERATE: &str = "till.operate";
const READ: &str = "sale.read";

/// One line of a new sale: a product and a quantity. The server reads the
/// name and price from the catalogue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SaleLineRequest {
    pub product_id: Uuid,
    pub quantity: u32,
}

/// Who reads a sale: a member's own token (`sale.read`), or a till terminal,
/// which sees every sale with `sale.read` and its own till sessions' sales
/// with `sale.read_own`.
pub enum SaleReader<'a> {
    Member(&'a SignedIn),
    Terminal(&'a Cashier),
}

/// A sale as the API shows it: its lines, its tender and its receipt number
/// (null until completed; a voided sale never gets one). `$1` is the sale id;
/// RLS keeps it to the session organization. `$2` is the reader's user id: the
/// customer's name is shown only to a reader holding `customer.read`, and a
/// command's stored answer passes none, so a name never sits in a replayed
/// result after an erase.
macro_rules! sale_json {
    () => {
        "SELECT json_build_object( \
           'sale_id', s.id, \
           'till_session_id', s.till_session_id, \
           'state', s.state, \
           'currency', s.currency, \
           'payable_minor', s.payable_minor, \
           'tax', CASE WHEN s.tax_rate_bp IS NULL THEN NULL ELSE json_build_object( \
                         'rate_percent', to_char(s.tax_rate_bp / 100.0, 'FM990.00'), \
                         'tax_minor', s.tax_minor, \
                         'net_minor', s.payable_minor - s.tax_minor) END, \
           'created_by_user_id', s.created_by_user_id, \
           'customer_id', s.customer_ref, \
           'customer_name', CASE WHEN s.customer_ref IS NOT NULL AND EXISTS ( \
                              SELECT 1 FROM organization.member_permissions_v1 cp \
                              WHERE cp.user_id = $2::uuid \
                                AND cp.membership_status = 'active' \
                                AND cp.permission_code = 'customer.read') \
                            THEN (SELECT c.display_name FROM commerce.customer_v1 c \
                                  WHERE c.id = s.customer_ref) END, \
           'created_at', to_char(s.created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'), \
           'completed_at', to_char(s.completed_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'), \
           'void_reason', s.void_reason, \
           'voided_at', to_char(s.voided_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'), \
           'receipt_number', (SELECT r.number FROM retail.receipts r \
                              WHERE r.organization_id = s.organization_id AND r.sale_id = s.id), \
           'provisional_reference', (SELECT o.provisional_ref FROM retail.offline_sales o \
                              WHERE o.organization_id = s.organization_id AND o.sale_id = s.id), \
           'made_at_ms', (SELECT (extract(epoch FROM o.made_at) * 1000)::bigint \
                              FROM retail.offline_sales o \
                              WHERE o.organization_id = s.organization_id AND o.sale_id = s.id), \
           'review_flags', (SELECT CASE WHEN cardinality(o.flags) = 0 THEN NULL \
                                        ELSE to_json(o.flags) END \
                              FROM retail.offline_sales o \
                              WHERE o.organization_id = s.organization_id AND o.sale_id = s.id), \
           'lines', (SELECT json_agg(json_build_object( \
                       'line_no', l.line_no, 'product_id', l.product_ref, \
                       'product_name', l.product_name, 'quantity', l.quantity, \
                       'unit_price_minor', l.unit_price_minor, \
                       'line_total_minor', l.line_total_minor) ORDER BY l.line_no) \
                     FROM retail.sale_lines l \
                     WHERE l.organization_id = s.organization_id AND l.sale_id = s.id), \
           'paid_minor', (SELECT coalesce(sum(t.amount_minor), 0)::bigint FROM retail.tenders t \
                          WHERE t.organization_id = s.organization_id AND t.sale_id = s.id), \
           'remaining_minor', CASE WHEN s.state = 'open' THEN s.payable_minor - \
                                (SELECT coalesce(sum(t.amount_minor), 0)::bigint \
                                 FROM retail.tenders t \
                                 WHERE t.organization_id = s.organization_id \
                                   AND t.sale_id = s.id) ELSE 0 END, \
           'tender', (SELECT json_build_object( \
                        'origin', t.origin, 'amount_minor', t.amount_minor, \
                        'cash_received_minor', t.cash_received_minor, \
                        'change_minor', t.change_minor) \
                      FROM retail.tenders t \
                      WHERE t.organization_id = s.organization_id AND t.sale_id = s.id \
                        AND (SELECT count(*) FROM retail.tenders c \
                             WHERE c.organization_id = s.organization_id \
                               AND c.sale_id = s.id) = 1), \
           'tenders', (SELECT coalesce(json_agg(json_build_object( \
                         'origin', t.origin, 'amount_minor', t.amount_minor, \
                         'cash_received_minor', t.cash_received_minor, \
                         'change_minor', t.change_minor, 'method', t.method, \
                         'reference', t.reference, \
                         'label', CASE WHEN t.origin = 'recorded_external' \
                                       THEN 'recorded_by_cashier' END) \
                         ORDER BY t.recorded_at, t.id), '[]'::json) \
                       FROM retail.tenders t \
                       WHERE t.organization_id = s.organization_id AND t.sale_id = s.id) \
         )::text \
         FROM retail.pos_sales s WHERE s.id = $1"
    };
}

pub(super) async fn sale_json(
    tx: &mut CommandTx<Retail>,
    sale_id: Uuid,
) -> Result<Value, sqlx::Error> {
    let text: String = tx
        .fetch_scalar(
            sqlx::query_scalar(sale_json!())
                .bind(sale_id)
                .bind(None::<Uuid>),
        )
        .await?;
    serde_json::from_str(&text).map_err(|e| sqlx::Error::Decode(Box::new(e)))
}

pub(super) fn refuse(code: &'static str) -> Result<Decision, sqlx::Error> {
    Ok(Decision::Refuse { code })
}

pub(super) fn currency(text: &str) -> Result<Currency, sqlx::Error> {
    text.trim()
        .parse()
        .map_err(|_| sqlx::Error::Protocol("unsupported currency in retail".into()))
}

fn state(text: &str) -> Result<SaleState, sqlx::Error> {
    match text {
        "open" => Ok(SaleState::Open),
        "completed" => Ok(SaleState::Completed),
        "voided" => Ok(SaleState::Voided),
        _ => Err(sqlx::Error::Protocol("unknown sale state".into())),
    }
}

/// `create_sale` (04 §8.4; POS-02; CR-V20): permission `sale.create`, keyed
/// by the device's sale id (a UUID v7 made within the last 10 minutes, at
/// most 2 ahead: `sale_id_invalid`). Only on the device's till, while its
/// session is `open` (`session_closed`), and only by the cashier who opened
/// it (`not_permitted`, also for an R-10 takeover). Each product must be
/// this organization's (`product_not_found`) and active
/// (`product_inactive`); its name and price are snapshotted and the payable
/// amount computed (`amount_out_of_range` above K10,000,000). Malformed lines
/// (`empty_sale`, `too_many_lines`, `quantity_invalid`) are refused before
/// the transaction.
pub async fn create_sale(
    pool: &PgPool,
    cashier: &Cashier,
    correlation_id: &str,
    sale_id: Uuid,
    lines: &[SaleLineRequest],
) -> Result<Completed, CommandError> {
    create_sale_with_customer(pool, cashier, correlation_id, sale_id, lines, None).await
}

/// [`create_sale`] for a sale that may name a customer (V24, decided 24 Dec
/// 2026). The customer is read through `commerce.customer_v1`: it must be
/// this organization's (`customer_not_found`) and not erased
/// (`customer_erased`). The sale keeps the id only and never changes it. A
/// sale that names no customer is a walk-in sale, as before.
pub async fn create_sale_with_customer(
    pool: &PgPool,
    cashier: &Cashier,
    correlation_id: &str,
    sale_id: Uuid,
    lines: &[SaleLineRequest],
    customer: Option<Uuid>,
) -> Result<Completed, CommandError> {
    let quantities: Vec<u32> = lines.iter().map(|l| l.quantity).collect();
    check_lines(&quantities).map_err(|e| CommandError::Refused(e.code()))?;
    let key: IdempotencyKey = sale_id
        .to_string()
        .parse()
        .map_err(|_| CommandError::Refused("sale_id_invalid"))?;
    let mut canonical = sale_id.to_string();
    for line in lines {
        canonical.push_str(&format!("\n{}:{}", line.product_id, line.quantity));
    }
    if let Some(customer) = customer {
        canonical.push_str(&format!("\ncustomer:{customer}"));
    }
    let command = Command::new(
        "create_sale",
        key,
        Fingerprint::new(1, canonical.as_bytes()),
        correlation_id,
    );
    let lines = lines.to_vec();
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
            let lines = lines.clone();
            Box::pin(async move {
                // Retail's lifecycle only (POS-26).
                if let Some(refusal) = require_product(tx, Product::Retail).await? {
                    return Ok(refusal);
                }
                let now_ms: i64 = tx
                    .fetch_scalar(sqlx::query_scalar(
                        "SELECT (extract(epoch FROM clock_timestamp()) * 1000)::bigint",
                    ))
                    .await?;
                if let Err(e) = check_sale_id(sale_id, now_ms) {
                    return refuse(e.code());
                }

                let session: Option<(Uuid, String, Uuid, String)> = tx
                    .fetch_optional(
                        sqlx::query_as(
                            "SELECT id, state, opened_by_user_id, currency::text \
                         FROM retail.till_sessions \
                         WHERE till_id = $1 AND state IN ('open', 'counting') FOR SHARE",
                        )
                        .bind(device_till),
                    )
                    .await?;
                let Some((session_id, session_state, opener, session_currency)) = session else {
                    return refuse("session_closed");
                };
                if session_state != "open" {
                    return refuse("session_closed");
                }
                if opener != user_id {
                    return refuse("not_permitted");
                }
                let session_currency = currency(&session_currency)?;

                if let Some(customer) = customer {
                    let named: Option<(String,)> = tx
                        .fetch_optional(
                            sqlx::query_as("SELECT status FROM commerce.customer_v1 WHERE id = $1")
                                .bind(customer),
                        )
                        .await?;
                    match named.as_ref().map(|n| n.0.as_str()) {
                        None => return refuse("customer_not_found"),
                        Some("erased") => return refuse("customer_erased"),
                        Some(_) => {}
                    }
                }

                // A sale id names one sale: another path (an offline sale
                // synced or held under it) may already hold it.
                if sale_id_in_use(tx, sale_id).await? {
                    return refuse("sale_exists");
                }
                let priced = match price_lines(tx, &lines, session_currency, false).await? {
                    Ok(priced) => priced,
                    Err(code) => return refuse(code),
                };
                let context = SaleContext {
                    sale_id,
                    session_id,
                    user_id,
                    device_id,
                    cashier_session,
                    currency: session_currency,
                };
                if let Err(code) = insert_sale(tx, context, priced, customer, None).await? {
                    return refuse(code);
                }
                Ok(Decision::Commit {
                    result: sale_json(tx, sale_id).await?,
                    audit: Audit::new("create_sale", "pos_sale", sale_id),
                    events: vec![],
                })
            })
        },
    )
    .await
}

/// What a new sale is made of besides its lines: who sells it, where and in
/// which currency. Shared by an online sale and a synced offline one.
#[derive(Debug, Clone, Copy)]
pub(super) struct SaleContext {
    pub(super) sale_id: Uuid,
    pub(super) session_id: Uuid,
    pub(super) user_id: Uuid,
    pub(super) device_id: Uuid,
    pub(super) cashier_session: Uuid,
    pub(super) currency: Currency,
}

/// A line with its product's name and the unit price it is sold at.
pub(super) type Priced = Vec<(SaleLineRequest, String, SaleLine)>;

/// Reads each line's product (this organization's, active, in the session's
/// currency) and prices it from the catalogue; a product no longer sold is
/// refused unless `allow_inactive` (a held offline sale is judged by a
/// person). `Err(code)` is a business
/// refusal: `product_not_found`, `product_inactive`, `currency_mismatch`.
pub(super) async fn price_lines(
    tx: &mut CommandTx<Retail>,
    lines: &[SaleLineRequest],
    session_currency: Currency,
    allow_inactive: bool,
) -> Result<Result<Priced, &'static str>, sqlx::Error> {
    let ids: Vec<Uuid> = lines.iter().map(|l| l.product_id).collect();
    let products: Vec<(Uuid, String, i64, String, bool)> = tx
        .fetch_all(
            sqlx::query_as(
                "SELECT id, name, unit_price_minor, currency::text, active \
             FROM retail.products WHERE id = ANY($1)",
            )
            .bind(&ids),
        )
        .await?;
    let mut priced = Vec::with_capacity(lines.len());
    for line in lines {
        let Some((_, name, price, product_currency, active)) =
            products.iter().find(|p| p.0 == line.product_id)
        else {
            return Ok(Err("product_not_found"));
        };
        if !active && !allow_inactive {
            return Ok(Err("product_inactive"));
        }
        if currency(product_currency)? != session_currency {
            return Ok(Err("currency_mismatch"));
        }
        priced.push((
            *line,
            name.clone(),
            SaleLine {
                quantity: line.quantity,
                unit_price: Money::new(*price, session_currency),
            },
        ));
    }
    Ok(Ok(priced))
}

/// Takes the transaction-scoped lock of a sale id.
pub(super) async fn lock_sale_id(
    tx: &mut CommandTx<Retail>,
    sale_id: Uuid,
) -> Result<(), sqlx::Error> {
    tx.execute(
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(format!("sale:{sale_id}")),
    )
    .await?;
    Ok(())
}

/// Takes the sale id's lock, then says whether a sale or
/// a held offline sale already uses it. Every path that creates a sale takes
/// this lock first, so two requests for one id are serialized.
pub(super) async fn sale_id_in_use(
    tx: &mut CommandTx<Retail>,
    sale_id: Uuid,
) -> Result<bool, sqlx::Error> {
    lock_sale_id(tx, sale_id).await?;
    tx.fetch_scalar(
        sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM retail.pos_sales WHERE id = $1) \
                 OR EXISTS (SELECT 1 FROM retail.held_sales WHERE sale_id = $1)",
        )
        .bind(sale_id),
    )
    .await
}

/// Inserts an open sale and its lines at the prices given: its payable
/// amount, and the tax rate in force and the tax part of it (V23), kept for
/// good. `Err(code)` is a business refusal from the amount (`amount_out_of_range`).
pub(super) async fn insert_sale(
    tx: &mut CommandTx<Retail>,
    context: SaleContext,
    priced: Priced,
    customer: Option<Uuid>,
    made_at_ms: Option<i64>,
) -> Result<Result<(), &'static str>, sqlx::Error> {
    let SaleContext {
        sale_id,
        session_id,
        user_id,
        device_id,
        cashier_session,
        currency: session_currency,
    } = context;
    let amounts: Vec<SaleLine> = priced.iter().map(|p| p.2).collect();
    let total = match payable(&amounts) {
        Ok(total) => total,
        Err(e) => return Ok(Err(e.code())),
    };

    // V23: the rate in force when the sale is made (for an offline sale, when
    // the device made it), and the tax part of its payable amount (prices
    // include tax), kept for good.
    let rate: Option<(i16,)> = tx
        .fetch_optional(
            sqlx::query_as(
                "SELECT rate_bp FROM retail.tax_rates \
                 WHERE effective_from <= COALESCE(\
                   to_timestamp($1::double precision / 1000.0), clock_timestamp()) \
                 ORDER BY effective_from DESC, created_at DESC, id DESC LIMIT 1",
            )
            .bind(made_at_ms),
        )
        .await?;
    let (tax_rate_bp, tax_minor) = match rate {
        None => (None, None),
        Some((bp,)) => {
            let rate = u16::try_from(bp)
                .ok()
                .and_then(TaxRate::from_basis_points)
                .ok_or_else(|| sqlx::Error::Protocol("tax rate out of range".into()))?;
            (
                Some(bp),
                Some(tax::split(total.amount_minor(), rate).tax_minor),
            )
        }
    };

    tx.execute(
        sqlx::query(
            "INSERT INTO retail.pos_sales \
         (id, organization_id, till_session_id, created_by_user_id, device_ref, \
          cashier_session_ref, state, currency, payable_minor, created_at, version, \
          customer_ref, tax_rate_bp, tax_minor) \
         VALUES ($1, $2, $3, $4, $5, $6, 'open', $7, $8, clock_timestamp(), 1, $9, \
                 $10, $11)",
        )
        .bind(sale_id)
        .bind(tx.organization_id().as_uuid())
        .bind(session_id)
        .bind(user_id)
        .bind(device_id)
        .bind(cashier_session)
        .bind(session_currency.as_str())
        .bind(total.amount_minor())
        .bind(customer)
        .bind(tax_rate_bp)
        .bind(tax_minor),
    )
    .await?;
    let mut line_nos = Vec::new();
    let mut refs = Vec::new();
    let mut names = Vec::new();
    let mut quantities = Vec::new();
    let mut prices = Vec::new();
    let mut totals = Vec::new();
    for (n, (line, name, amount)) in (1i16..).zip(priced) {
        let price = amount.unit_price.amount_minor();
        line_nos.push(n);
        refs.push(line.product_id);
        names.push(name);
        quantities.push(i32::try_from(line.quantity).unwrap_or(i32::MAX));
        prices.push(price);
        totals.push(price * i64::from(line.quantity));
    }
    tx.execute(
        sqlx::query(
            "INSERT INTO retail.sale_lines \
         (organization_id, sale_id, line_no, product_ref, product_name, quantity, \
          unit_price_minor, line_total_minor) \
         SELECT $1, $2, x.n, x.product, x.name, x.quantity, x.price, x.total \
         FROM unnest($3::smallint[], $4::uuid[], $5::text[], $6::integer[], \
                     $7::bigint[], $8::bigint[]) \
              AS x(n, product, name, quantity, price, total)",
        )
        .bind(tx.organization_id().as_uuid())
        .bind(sale_id)
        .bind(&line_nos)
        .bind(&refs)
        .bind(&names)
        .bind(&quantities)
        .bind(&prices)
        .bind(&totals),
    )
    .await?;
    Ok(Ok(()))
}

/// Locks the sale's till session `FOR SHARE`, then the sale `FOR UPDATE`
/// (the lock order), and returns the session's till, state and opener and
/// the sale's state, payable amount, currency and creator. `None` when the
/// sale isn't this organization's.
pub(super) async fn lock_sale(
    tx: &mut CommandTx<Retail>,
    sale_id: Uuid,
) -> Result<Option<LockedSale>, sqlx::Error> {
    let session: Option<(Uuid,)> = tx
        .fetch_optional(
            sqlx::query_as("SELECT till_session_id FROM retail.pos_sales WHERE id = $1")
                .bind(sale_id),
        )
        .await?;
    let Some((session_id,)) = session else {
        return Ok(None);
    };
    let (till_id, session_state, opener): (Uuid, String, Uuid) = tx
        .fetch_optional(
            sqlx::query_as(
                "SELECT till_id, state, opened_by_user_id FROM retail.till_sessions \
                 WHERE id = $1 FOR SHARE",
            )
            .bind(session_id),
        )
        .await?
        .ok_or_else(|| sqlx::Error::Protocol("a sale's till session is missing".into()))?;
    let (sale_state, payable_minor, sale_currency, creator): (String, i64, String, Uuid) = tx
        .fetch_optional(
            sqlx::query_as(
                "SELECT state, payable_minor, currency::text, created_by_user_id \
                 FROM retail.pos_sales WHERE id = $1 FOR UPDATE",
            )
            .bind(sale_id),
        )
        .await?
        .ok_or_else(|| sqlx::Error::Protocol("a sale vanished under its lock".into()))?;
    Ok(Some(LockedSale {
        session_id,
        till_id,
        session_open: session_state == "open",
        opener,
        state: state(&sale_state)?,
        payable: Money::new(payable_minor, currency(&sale_currency)?),
        creator,
    }))
}

pub(super) struct LockedSale {
    pub(super) session_id: Uuid,
    pub(super) till_id: Uuid,
    pub(super) session_open: bool,
    pub(super) opener: Uuid,
    pub(super) state: SaleState,
    pub(super) payable: Money,
    pub(super) creator: Uuid,
}

/// `tender_sale` (04 §8.4; POS-03, POS-04; V29 safe defaults): the Phase 1
/// call, one cash tender for the whole payable amount, whatever the split
/// setting; see [`record_tender`].
pub async fn tender_sale(
    pool: &PgPool,
    cashier: &Cashier,
    key: IdempotencyKey,
    correlation_id: &str,
    sale_id: Uuid,
    client: ClientFigures,
) -> Result<Completed, CommandError> {
    let intent = TenderIntent {
        payable: client.payable,
        amount: None,
        kind: TenderKind::Cash {
            received: client.cash_received,
            change: client.change,
        },
    };
    record_tender(pool, cashier, key, correlation_id, sale_id, intent, false).await
}

/// What a tender says, for the command's fingerprint. A whole cash tender
/// keeps its Phase 1 text, so keys stored before V25 still match.
pub(super) fn canonical_tender(sale_id: Uuid, intent: &TenderIntent) -> String {
    let payable = intent.payable;
    let amount = intent.amount.map(|a| a.amount_minor());
    match &intent.kind {
        TenderKind::Cash { received, change } => {
            let mut text = format!(
                "{sale_id}\n{}\n{}\n{}\n{}\n{}\n{}",
                payable.currency(),
                payable.amount_minor(),
                received.currency(),
                received.amount_minor(),
                change.currency(),
                change.amount_minor(),
            );
            if let Some(amount) = amount {
                text.push_str(&format!("\namount\n{amount}"));
            }
            text
        }
        TenderKind::Recorded { method, reference } => format!(
            "{sale_id}\nrecorded_external\n{}\n{}\n{}\n{}\n{}",
            payable.currency(),
            payable.amount_minor(),
            amount.map_or_else(|| "rest".to_owned(), |a| a.to_string()),
            method.as_str(),
            reference.as_deref().unwrap_or(""),
        ),
    }
}

/// `record_tender` (04 §8.4; POS-03, POS-04, POS-19, POS-20; V25; V29 safe
/// defaults): permission `sale.create`, by the till session's opener on its
/// till (`not_permitted`). One tender of an open sale, cash or a payment the
/// cashier records as made outside Scanpay (never verified, never till
/// cash), for `amount` or, if none, for everything left. The sale stays open
/// until its tenders cover the payable amount stored at creation, and the
/// tender that covers it completes it, issues its receipt number from the
/// till's counter (`B01-<till>-<sequence>`) and takes its tracked products
/// out of stock (POS-13), in the same transaction. The client's figures are
/// compared, never trusted (`total_mismatch`, `change_mismatch`,
/// `underpaid`); a tender over what is left is refused
/// (`amount_exceeds_remaining`), never turned into change, and nothing is
/// recorded on a refusal. Cash puts its received amount and change on the
/// till session; a recorded tender writes no cash movement. With
/// `split_enabled` off (the deployment's setting), only one cash tender for
/// the whole amount is accepted (`tender_kind_disabled`).
/// `sale_not_found` (also another organization's), `sale_not_open`,
/// `session_closed`, `too_many_tenders`, `tender_amount_invalid`.
/// Audited as `tender_sale`, or, for a recorded tender, `record_external_tender`.
/// Publishes `pos_sale.completed` when it completes the sale.
pub async fn record_tender(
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
    // One command kind for both origins: a key is scoped to its kind, so a
    // second kind would let one key run twice. Only the audit action differs.
    let action = if recorded {
        "record_external_tender"
    } else {
        "tender_sale"
    };
    let mut command = Command::new(
        "tender_sale",
        key,
        Fingerprint::new(1, canonical.as_bytes()),
        correlation_id,
    );
    if recorded {
        command = command.sensitive().target("pos_sale", sale_id);
    }
    let (device_till, user_id) = (cashier.till_id(), cashier.user_id());
    CommandTx::run_pos(
        pool,
        cashier,
        CREATE,
        command,
        |tx: &mut CommandTx<Retail>| {
            let intent = intent.clone();
            Box::pin(async move {
                // Retail's lifecycle only (POS-26).
                if let Some(refusal) = require_product(tx, Product::Retail).await? {
                    return Ok(refusal);
                }
                let Some(sale) = lock_sale(tx, sale_id).await? else {
                    return refuse("sale_not_found");
                };
                if sale.till_id != device_till || sale.opener != user_id {
                    return refuse("not_permitted");
                }
                apply_tender(
                    tx,
                    sale_id,
                    sale,
                    intent,
                    Tendering {
                        split_enabled,
                        user_id,
                        action,
                        stock_skip_by: None,
                    },
                )
                .await
            })
        },
    )
    .await
}

/// Records one tender of a locked sale and, when it covers the payable
/// amount, completes the sale, issues its receipt number and takes its
/// tracked products out of stock, all in the caller's transaction. Shared by
/// `record_tender` and the offline sync. The caller has already checked who
/// may tender; `action` is the audit action.
/// Who tenders, how, and what to do about stock for [`apply_tender`].
pub(super) struct Tendering {
    /// More than one tender may pay the sale (V25).
    pub(super) split_enabled: bool,
    /// Recorded as having taken the money and moved the stock.
    pub(super) user_id: Uuid,
    /// The audit action.
    pub(super) action: &'static str,
    /// The reviewer who said a stock count already holds this offline sale,
    /// so its units are not taken out again; `None` takes every unit out.
    pub(super) stock_skip_by: Option<Uuid>,
}

pub(super) async fn apply_tender(
    tx: &mut CommandTx<Retail>,
    sale_id: Uuid,
    sale: LockedSale,
    intent: TenderIntent,
    by: Tendering,
) -> Result<Decision, sqlx::Error> {
    let Tendering {
        split_enabled,
        user_id,
        action,
        stock_skip_by,
    } = by;
    let (applied, tenders): (i64, i64) = tx
        .fetch_optional(
            sqlx::query_as(
                "SELECT coalesce(sum(amount_minor), 0)::bigint, count(*) \
                 FROM retail.tenders WHERE sale_id = $1",
            )
            .bind(sale_id),
        )
        .await?
        .ok_or(sqlx::Error::RowNotFound)?;
    let balance = Balance {
        state: sale.state,
        payable: sale.payable,
        applied: Money::new(applied, sale.payable.currency()),
        tenders,
    };
    let settlement = match settle_tender(balance, intent.clone(), split_enabled) {
        Ok(settlement) => settlement,
        Err(e) => return refuse(e.code()),
    };
    if !sale.session_open {
        return refuse("session_closed");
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
            "INSERT INTO retail.tenders \
         (id, organization_id, sale_id, origin, currency, amount_minor, \
          cash_received_minor, change_minor, cash_returned_minor, method, reference, \
          recorded_by_user_id, recorded_at) \
         VALUES ($1, $2, $3, $9, $4, $5, $6, $7, 0, $10, $11, $8, clock_timestamp())",
        )
        .bind(new_id())
        .bind(organization)
        .bind(sale_id)
        .bind(settlement.applied.currency().as_str())
        .bind(settlement.applied.amount_minor())
        .bind(settlement.received.amount_minor())
        .bind(settlement.change.amount_minor())
        .bind(user_id)
        .bind(origin)
        .bind(method)
        .bind(reference),
    )
    .await?;
    for (kind, amount) in [
        ("sale_in", settlement.received.amount_minor()),
        ("change_out", settlement.change.amount_minor()),
    ] {
        if amount > 0 {
            tx.execute(
                sqlx::query(
                    "INSERT INTO retail.cash_movements \
                 (id, organization_id, till_session_id, kind, amount_minor, \
                  source_ref, occurred_at) \
                 VALUES ($1, $2, $3, $4, $5, $6, clock_timestamp())",
                )
                .bind(new_id())
                .bind(organization)
                .bind(sale.session_id)
                .bind(kind)
                .bind(amount)
                .bind(sale_id),
            )
            .await?;
        }
    }
    let audit = Audit::new(action, "pos_sale", sale_id);
    if !settlement.completes {
        return Ok(Decision::Commit {
            result: sale_json(tx, sale_id).await?,
            audit,
            events: vec![],
        });
    }

    let number = issue_receipt_number(tx, sale.till_id).await?;
    tx.execute(
        sqlx::query(
            "INSERT INTO retail.receipts \
         (id, organization_id, sale_id, till_id, number, issued_at) \
         VALUES ($1, $2, $3, $4, $5, clock_timestamp())",
        )
        .bind(new_id())
        .bind(organization)
        .bind(sale_id)
        .bind(sale.till_id)
        .bind(number),
    )
    .await?;
    tx.execute(
        sqlx::query(
            "UPDATE retail.pos_sales SET state = 'completed', \
         completed_at = clock_timestamp(), version = version + 1 WHERE id = $1",
        )
        .bind(sale_id),
    )
    .await?;
    take_out_sold(tx, sale_id, user_id, stock_skip_by).await?;
    let (cash_minor, recorded_minor): (i64, i64) = tx
        .fetch_optional(
            sqlx::query_as(
                "SELECT coalesce(sum(amount_minor) FILTER (WHERE origin = 'cash'), \
                                 0)::bigint, \
                        coalesce(sum(amount_minor) FILTER \
                                 (WHERE origin = 'recorded_external'), 0)::bigint \
                 FROM retail.tenders WHERE sale_id = $1",
            )
            .bind(sale_id),
        )
        .await?
        .ok_or(sqlx::Error::RowNotFound)?;
    Ok(Decision::Commit {
        result: sale_json(tx, sale_id).await?,
        audit,
        // An open sale is version 1; completing it is its only
        // other version, however many tenders it took.
        events: vec![Event::new(
            "pos_sale.completed",
            1,
            "pos_sale",
            sale_id,
            2,
            json!({
                "sale_id": sale_id,
                "currency": settlement.applied.currency().as_str(),
                "amount_minor": sale.payable.amount_minor(),
                "cash_minor": cash_minor,
                "recorded_external_minor": recorded_minor,
            }),
        )],
    })
}

/// `void_sale` (04 §8.4; POS-06; V20, CR-V20; V25): at a terminal of the sale's
/// till, by a member with `sale.void` (Owner, Manager; also in an R-10
/// takeover), or the sale's own cashier with `sale.void_own` while they
/// hold its till session (`not_permitted`). Only an open sale
/// (`sale_has_tender` for a completed one, `sale_not_open`), and never one
/// holding a recorded tender (`sale_has_recorded_tender`: Scanpay can't hand
/// that payment back). A partly paid sale holding only cash is abandoned and
/// its cash goes back out of the till (`abandon_out`), unless the session no
/// longer holds it (`insufficient_cash`). With a reason of 1 to 200 characters
/// (`reason_required`, `reason_too_long`, `reason_invalid`, refused before
/// the transaction). Audited, and an authorization refusal is audited too.
pub async fn void_sale(
    pool: &PgPool,
    cashier: &Cashier,
    key: IdempotencyKey,
    correlation_id: &str,
    sale_id: Uuid,
    reason: &str,
) -> Result<Completed, CommandError> {
    let reason = void_reason(reason).map_err(|e| CommandError::Refused(e.code()))?;
    let command = Command::new(
        "void_sale",
        key,
        Fingerprint::new(1, format!("{sale_id}\n{reason}").as_bytes()),
        correlation_id,
    )
    .sensitive()
    .target("pos_sale", sale_id);
    let (device_till, user_id) = (cashier.till_id(), cashier.user_id());
    CommandTx::run_pos(
        pool,
        cashier,
        OPERATE,
        command,
        |tx: &mut CommandTx<Retail>| {
            Box::pin(void_at(tx, device_till, user_id, sale_id, reason.clone()))
        },
    )
    .await
}

/// `void_disconnected_sale` (slice 2c; Mwapsam, 2 Jan 2027): an Owner or Manager
/// voids what a disconnected till left open, so its session can close, on
/// their own phone with a step-up (`step_up_required`) or at another till with
/// their PIN. By [`void_sale`]'s rules, and `till_still_connected` while the
/// till has an active device.
pub async fn void_disconnected_sale(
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
        "void_disconnected_sale",
        key,
        Fingerprint::new(1, canonical.as_bytes()),
        correlation_id,
    )
    .sensitive()
    .target("pos_sale", sale_id);
    let user = decider.user_id();
    decider
        .run(
            pool,
            "sale.void",
            command,
            move |tx: &mut CommandTx<Retail>| {
                let reason = reason.clone();
                Box::pin(async move {
                    let till = disconnected_till(
                        tx,
                        "SELECT ts.till_id FROM retail.pos_sales s \
                 JOIN retail.till_sessions ts ON ts.id = s.till_session_id WHERE s.id = $1",
                        sale_id,
                        "sale_not_found",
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

/// The void itself, of a sale of `device_till`, as [`void_sale`] says.
async fn void_at(
    tx: &mut CommandTx<Retail>,
    device_till: Uuid,
    user_id: Uuid,
    sale_id: Uuid,
    reason: String,
) -> Result<Decision, sqlx::Error> {
    // Retail's lifecycle only (POS-26).
    if let Some(refusal) = require_product(tx, Product::Retail).await? {
        return Ok(refusal);
    }
    let Some(sale) = lock_sale(tx, sale_id).await? else {
        return refuse("sale_not_found");
    };
    if sale.till_id != device_till {
        return refuse("not_permitted");
    }
    let held: Vec<(String,)> = tx
        .fetch_all(
            sqlx::query_as(
                "SELECT permission_code FROM organization.member_permissions_v1 \
                         WHERE user_id = $1 AND membership_status = 'active' \
                           AND permission_code IN ('sale.void', 'sale.void_own')",
            )
            .bind(user_id),
        )
        .await?;
    let holds = |code: &str| held.iter().any(|(p,)| p == code);
    let own = sale.creator == user_id && sale.opener == user_id;
    if !(holds("sale.void") || (own && holds("sale.void_own"))) {
        return refuse("not_permitted");
    }
    let (recorded, cash): (bool, i64) = tx
        .fetch_optional(
            sqlx::query_as(
                "SELECT coalesce(bool_or(origin = 'recorded_external'), false), \
                                    coalesce(sum(amount_minor) FILTER (WHERE origin = 'cash'), \
                                             0)::bigint \
                             FROM retail.tenders WHERE sale_id = $1",
            )
            .bind(sale_id),
        )
        .await?
        .ok_or(sqlx::Error::RowNotFound)?;
    if let Err(e) = void(sale.state, recorded, &reason) {
        return refuse(e.code());
    }
    // Abandoning a partly paid sale hands its cash back (V25), so the
    // session must still hold it: a refund paid out of this session
    // for an earlier session's sale may have spent it. Locked
    // FOR UPDATE, like a payout, so the two take turns.
    if cash > 0 {
        tx.execute(
            sqlx::query("SELECT 1 FROM retail.till_sessions WHERE id = $1 FOR UPDATE")
                .bind(sale.session_id),
        )
        .await?;
        let expected: i64 = tx
            .fetch_scalar(sqlx::query_scalar(EXPECTED_CASH).bind(sale.session_id))
            .await?;
        if expected < cash {
            return refuse("insufficient_cash");
        }
        tx.execute(
            sqlx::query(
                "INSERT INTO retail.cash_movements \
                             (id, organization_id, till_session_id, kind, amount_minor, \
                              source_ref, occurred_at) \
                             VALUES ($1, $2, $3, 'abandon_out', $4, $5, clock_timestamp())",
            )
            .bind(new_id())
            .bind(tx.organization_id().as_uuid())
            .bind(sale.session_id)
            .bind(cash)
            .bind(sale_id),
        )
        .await?;
    }
    tx.execute(
        sqlx::query(
            "UPDATE retail.pos_sales SET state = 'voided', void_reason = $2, \
                     voided_by_user_id = $3, voided_at = clock_timestamp(), \
                     version = version + 1 WHERE id = $1",
        )
        .bind(sale_id)
        .bind(&reason)
        .bind(user_id),
    )
    .await?;
    Ok(Decision::Commit {
        result: sale_json(tx, sale_id).await?,
        audit: Audit::new("void_sale", "pos_sale", sale_id),
        events: vec![],
    })
}

/// A sale of the session organization, as [`create_sale`] returns it, or
/// `None` if there is none the reader may see. A member needs `sale.read`
/// (`not_permitted`); a terminal sees any sale with `sale.read` and, with
/// `sale.read_own`, the sales its cashier made, on anyone's drawer, and every
/// sale of till sessions they opened (slice 2c, decided 27 Dec 2026).
pub async fn read_sale(
    pool: &PgPool,
    reader: SaleReader<'_>,
    sale_id: Uuid,
) -> Result<Option<Value>, CommandError> {
    let text: Option<(String,)> = match reader {
        SaleReader::Member(signed_in) => {
            let mut tx = ReadTx::<Retail>::begin_member(pool, signed_in, Some(READ)).await?;
            let text = tx
                .fetch_optional(
                    sqlx::query_as(sale_json!())
                        .bind(sale_id)
                        .bind(signed_in.user_id()),
                )
                .await?;
            tx.finish().await?;
            text
        }
        SaleReader::Terminal(cashier) => {
            let mut tx = ReadTx::<Retail>::begin_pos(pool, cashier, None).await?;
            let text = tx
                .fetch_optional(
                    sqlx::query_as(concat!(
                        sale_json!(),
                        " AND EXISTS (SELECT 1 FROM organization.member_permissions_v1 p \
                           WHERE p.user_id = $2 AND p.membership_status = 'active' \
                             AND (p.permission_code = 'sale.read' \
                                  OR (p.permission_code = 'sale.read_own' \
                                      AND (s.created_by_user_id = $2 \
                                           OR EXISTS (SELECT 1 FROM retail.till_sessions ts \
                                                      WHERE ts.id = s.till_session_id \
                                                        AND ts.opened_by_user_id = $2)))))"
                    ))
                    .bind(sale_id)
                    .bind(cashier.user_id()),
                )
                .await?;
            tx.finish().await?;
            text
        }
    };
    text.map(|(text,)| serde_json::from_str(&text))
        .transpose()
        .map_err(|e| CommandError::Database(sqlx::Error::Decode(Box::new(e))))
}

/// What [`list_sales`] reads: a page of at most `limit` sales after the sale
/// `after` (newest first), optionally of one till session or in one state.
#[derive(Debug, Clone)]
pub struct SaleQuery {
    pub after: Option<Uuid>,
    pub limit: u16,
    pub till_session_id: Option<Uuid>,
    pub state: Option<SaleState>,
    /// Only the sales that name this customer (V24).
    pub customer_id: Option<Uuid>,
    /// Only the sales an offline device made under this provisional
    /// reference (V28). A reference is unique per device, not per
    /// organization, so more than one sale can match.
    pub provisional_reference: Option<String>,
    /// Only the sales the reader made themselves (slice 2c).
    pub mine: bool,
}

/// One page of sale summaries.
#[derive(Debug, serde::Serialize)]
pub struct SalePage {
    pub sales: Vec<Value>,
    /// The last sale's id when more follow; pass it as `after`.
    pub next_cursor: Option<Uuid>,
}

/// Sale summaries, newest first (created time, then id), after the sale
/// `$1` if given; `$2` a till session, `$3` a state, `$4` the row limit, `$5` a
/// customer, `$6` a provisional reference, `$7` who made them.
/// An unknown cursor matches nothing. RLS keeps it to the session
/// organization.
macro_rules! sale_summaries {
    () => {
        concat!(
            "SELECT s.id, json_build_object( \
           'sale_id', s.id, \
           'till_session_id', s.till_session_id, \
           'state', s.state, \
           'currency', s.currency, \
           'payable_minor', s.payable_minor, \
           'refunded_minor', ",
            refunded_minor!(),
            ", \
           'customer_id', s.customer_ref, \
           'receipt_number', (SELECT r.number FROM retail.receipts r \
                              WHERE r.organization_id = s.organization_id AND r.sale_id = s.id), \
           'provisional_reference', (SELECT o.provisional_ref FROM retail.offline_sales o \
                                     WHERE o.organization_id = s.organization_id \
                                       AND o.sale_id = s.id), \
           'created_at', to_char(s.created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'), \
           'completed_at', to_char(s.completed_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'), \
           'voided_at', to_char(s.voided_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"') \
         )::text \
         FROM retail.pos_sales s \
         WHERE ($1::uuid IS NULL \
                OR (s.created_at, s.id) < (SELECT c.created_at, c.id FROM retail.pos_sales c \
                                           WHERE c.id = $1)) \
           AND ($2::uuid IS NULL OR s.till_session_id = $2) \
           AND ($3::text IS NULL OR s.state = $3) \
           AND ($5::uuid IS NULL OR s.customer_ref = $5) \
           AND ($6::text IS NULL OR EXISTS (SELECT 1 FROM retail.offline_sales o \
                                            WHERE o.organization_id = s.organization_id \
                                              AND o.sale_id = s.id AND o.provisional_ref = $6)) \
           AND ($7::uuid IS NULL OR s.created_by_user_id = $7)"
        )
    };
}

/// `list_sales` (05 §2): one page of sale summaries, newest first; lines
/// come from [`read_sale`]. A member needs `sale.read` (`not_permitted`); a
/// terminal lists every sale with `sale.read` and, with `sale.read_own`, the
/// sales its cashier made and every sale of till sessions they opened. The
/// caller bounds `limit`.
pub async fn list_sales(
    pool: &PgPool,
    reader: SaleReader<'_>,
    query: SaleQuery,
) -> Result<SalePage, CommandError> {
    let fetch = i64::from(query.limit) + 1;
    let state = query.state.map(SaleState::as_str);
    let user = match reader {
        SaleReader::Member(signed_in) => signed_in.user_id(),
        SaleReader::Terminal(cashier) => cashier.user_id(),
    };
    let made_by = query.mine.then_some(user);
    let rows: Vec<(Uuid, String)> = match reader {
        SaleReader::Member(signed_in) => {
            let mut tx = ReadTx::<Retail>::begin_member(pool, signed_in, Some(READ)).await?;
            let rows = tx
                .fetch_all(
                    sqlx::query_as(concat!(
                        sale_summaries!(),
                        " ORDER BY s.created_at DESC, s.id DESC LIMIT $4"
                    ))
                    .bind(query.after)
                    .bind(query.till_session_id)
                    .bind(state)
                    .bind(fetch)
                    .bind(query.customer_id)
                    .bind(query.provisional_reference.as_deref())
                    .bind(made_by),
                )
                .await?;
            tx.finish().await?;
            rows
        }
        SaleReader::Terminal(cashier) => {
            let mut tx = ReadTx::<Retail>::begin_pos(pool, cashier, None).await?;
            let rows = tx
                .fetch_all(
                    sqlx::query_as(concat!(
                        sale_summaries!(),
                        " AND EXISTS (SELECT 1 FROM organization.member_permissions_v1 p \
                           WHERE p.user_id = $8 AND p.membership_status = 'active' \
                             AND (p.permission_code = 'sale.read' \
                                  OR (p.permission_code = 'sale.read_own' \
                                      AND (s.created_by_user_id = $8 \
                                           OR EXISTS (SELECT 1 FROM retail.till_sessions ts \
                                                      WHERE ts.id = s.till_session_id \
                                                        AND ts.opened_by_user_id = $8))))) \
                         ORDER BY s.created_at DESC, s.id DESC LIMIT $4"
                    ))
                    .bind(query.after)
                    .bind(query.till_session_id)
                    .bind(state)
                    .bind(fetch)
                    .bind(query.customer_id)
                    .bind(query.provisional_reference.as_deref())
                    .bind(made_by)
                    .bind(user),
                )
                .await?;
            tx.finish().await?;
            rows
        }
    };
    let more = rows.len() > usize::from(query.limit);
    let mut sales = Vec::with_capacity(rows.len());
    let mut last = None;
    for (id, text) in rows.into_iter().take(usize::from(query.limit)) {
        sales.push(
            serde_json::from_str(&text)
                .map_err(|e| CommandError::Database(sqlx::Error::Decode(Box::new(e))))?,
        );
        last = Some(id);
    }
    Ok(SalePage {
        sales,
        next_cursor: if more { last } else { None },
    })
}
