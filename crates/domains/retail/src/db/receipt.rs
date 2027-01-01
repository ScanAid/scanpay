//! Phase 1 receipts and reprints (04 §8.4; POS-08, POS-09). A receipt is
//! read by whoever may read its sale; a reprint is recorded at a till
//! terminal, numbered per receipt, and never creates a sale or a new number
//! (decided 18 Dec 2026).
//!
//! A reprint takes its number by moving the receipt's `reprint_count`
//! forward in an `UPDATE`, which holds the receipt's row lock until commit,
//! so two reprints at once get consecutive numbers. It locks nothing else:
//! a completed sale never changes, and a reprint moves no cash.

use scanpay_tx::{
    Audit, Cashier, Command, CommandError, CommandTx, Completed, Decision, Fingerprint, ReadTx,
    domain::Retail,
};
use scanpay_types::{IdempotencyKey, new_id};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use super::{refund::refunded_minor, sale::SaleReader};

/// DEC-31: Owner, Manager and Cashier record reprints.
const REPRINT: &str = "receipt.reprint";
const READ: &str = "sale.read";

/// A receipt as the API shows it: number, issue time, the organization's
/// trading name (else its legal name, from shared's `organization_v1`), the
/// till that issued it, the sale's lines and cash tender, and how often it
/// has been reprinted. `refunded_minor` is the cash given back so far and each
/// line's `returned_quantity` what came back of it. `reprint` is null here; a
/// reprint fills it in. `tax` is the sale's own rate and tax part (V23), null
/// for a sale made with no rate set. `$1` is the number; RLS keeps it to the
/// session organization.
macro_rules! receipt_json {
    () => {
        concat!(
            "SELECT json_build_object( \
           'receipt_number', r.number, \
           'issued_at', to_char(r.issued_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'), \
           'organization_name', (SELECT coalesce(o.trading_name, o.legal_name) \
                                 FROM shared.organization_v1 o), \
           'till', json_build_object('till_id', t.id, 'code', t.code, 'name', t.name), \
           'sale_id', s.id, \
           'currency', s.currency, \
           'payable_minor', s.payable_minor, \
           'refunded_minor', ",
            refunded_minor!(),
            ", \
           'tax', CASE WHEN s.tax_rate_bp IS NULL THEN NULL ELSE json_build_object( \
                         'rate_percent', to_char(s.tax_rate_bp / 100.0, 'FM990.00'), \
                         'tax_minor', s.tax_minor, \
                         'net_minor', s.payable_minor - s.tax_minor) END, \
           'lines', (SELECT json_agg(json_build_object( \
                       'line_no', l.line_no, 'product_id', l.product_ref, \
                       'product_name', l.product_name, 'quantity', l.quantity, \
                       'unit_price_minor', l.unit_price_minor, \
                       'line_total_minor', l.line_total_minor, \
                       'returned_quantity', \
                         (SELECT coalesce(sum(b.quantity), 0)::bigint FROM retail.return_lines b \
                          WHERE b.organization_id = l.organization_id \
                            AND b.sale_id = l.sale_id AND b.line_no = l.line_no)) \
                       ORDER BY l.line_no) \
                     FROM retail.sale_lines l \
                     WHERE l.organization_id = s.organization_id AND l.sale_id = s.id), \
           'tender', (SELECT json_build_object( \
                        'origin', p.origin, 'amount_minor', p.amount_minor, \
                        'cash_received_minor', p.cash_received_minor, \
                        'change_minor', p.change_minor) \
                      FROM retail.tenders p \
                      WHERE p.organization_id = s.organization_id AND p.sale_id = s.id \
                        AND (SELECT count(*) FROM retail.tenders c \
                             WHERE c.organization_id = s.organization_id \
                               AND c.sale_id = s.id) = 1), \
           'tenders', (SELECT json_agg(json_build_object( \
                         'origin', p.origin, 'amount_minor', p.amount_minor, \
                         'cash_received_minor', p.cash_received_minor, \
                         'change_minor', p.change_minor, 'method', p.method, \
                         'reference', p.reference, \
                         'label', CASE WHEN p.origin = 'recorded_external' \
                                       THEN 'recorded_by_cashier' END) \
                         ORDER BY p.recorded_at, p.id) \
                       FROM retail.tenders p \
                       WHERE p.organization_id = s.organization_id AND p.sale_id = s.id), \
           'reprint_count', r.reprint_count, \
           'reprint', NULL \
         )::text \
         FROM retail.receipts r \
         JOIN retail.pos_sales s ON s.organization_id = r.organization_id AND s.id = r.sale_id \
         JOIN retail.tills t ON t.organization_id = r.organization_id AND t.id = r.till_id \
         WHERE r.number = $1"
        )
    };
}

fn parse(text: &str) -> Result<Value, sqlx::Error> {
    serde_json::from_str(text).map_err(|e| sqlx::Error::Decode(Box::new(e)))
}

/// The receipt numbered `number` in the session organization, or `None` if
/// there is none the reader may see. A member needs `sale.read`
/// (`not_permitted`); a terminal sees any receipt with `sale.read` and, with
/// `sale.read_own`, those of the sales its cashier may read: the ones they
/// made, and every one of till sessions they opened (slice 2c).
pub async fn read_receipt(
    pool: &PgPool,
    reader: SaleReader<'_>,
    number: &str,
) -> Result<Option<Value>, CommandError> {
    let text: Option<(String,)> = match reader {
        SaleReader::Member(signed_in) => {
            let mut tx = ReadTx::<Retail>::begin_member(pool, signed_in, Some(READ)).await?;
            let text = tx
                .fetch_optional(sqlx::query_as(receipt_json!()).bind(number))
                .await?;
            tx.finish().await?;
            text
        }
        SaleReader::Terminal(cashier) => {
            let mut tx = ReadTx::<Retail>::begin_pos(pool, cashier, None).await?;
            let text = tx
                .fetch_optional(
                    sqlx::query_as(concat!(
                        receipt_json!(),
                        " AND EXISTS (SELECT 1 FROM organization.member_permissions_v1 m \
                           WHERE m.user_id = $2 AND m.membership_status = 'active' \
                             AND (m.permission_code = 'sale.read' \
                                  OR (m.permission_code = 'sale.read_own' \
                                      AND (s.created_by_user_id = $2 \
                                           OR EXISTS (SELECT 1 FROM retail.till_sessions ts \
                                                      WHERE ts.id = s.till_session_id \
                                                        AND ts.opened_by_user_id = $2)))))"
                    ))
                    .bind(number)
                    .bind(cashier.user_id()),
                )
                .await?;
            tx.finish().await?;
            text
        }
    };
    text.map(|(text,)| parse(&text))
        .transpose()
        .map_err(CommandError::Database)
}

/// `reprint_receipt` (04 §8.4; POS-09): permission `receipt.reprint`, at a
/// till terminal, by a member who may read the receipt: any of the
/// organization's with `sale.read` (Owner, Manager), or, with
/// `sale.read_own` (Cashier), one from a till session they opened
/// (`not_permitted`). `receipt_not_found` (also another organization's).
/// The till needs no open session. Records who, when, which till and device,
/// with the receipt's next reprint number, and returns the receipt with
/// `reprint` filled in. Audited, and an authorization refusal is audited
/// too.
pub async fn reprint_receipt(
    pool: &PgPool,
    cashier: &Cashier,
    key: IdempotencyKey,
    correlation_id: &str,
    number: &str,
) -> Result<Completed, CommandError> {
    let command = Command::new(
        "reprint_receipt",
        key,
        Fingerprint::new(1, number.as_bytes()),
        correlation_id,
    )
    .sensitive();
    let number = number.to_owned();
    let (device_till, device_id, cashier_session, user_id) = (
        cashier.till_id(),
        cashier.device_id(),
        cashier.cashier_session_id(),
        cashier.user_id(),
    );
    CommandTx::run_pos(
        pool,
        cashier,
        REPRINT,
        command,
        |tx: &mut CommandTx<Retail>| {
            let number = number.clone();
            Box::pin(async move {
                let found: Option<(Uuid, Uuid)> = tx
                    .fetch_optional(
                        sqlx::query_as(
                            "SELECT r.id, ts.opened_by_user_id FROM retail.receipts r \
                             JOIN retail.pos_sales s \
                               ON s.organization_id = r.organization_id AND s.id = r.sale_id \
                             JOIN retail.till_sessions ts ON ts.id = s.till_session_id \
                             WHERE r.number = $1",
                        )
                        .bind(&number),
                    )
                    .await?;
                let Some((receipt_id, opener)) = found else {
                    return Ok(Decision::Refuse {
                        code: "receipt_not_found",
                    });
                };
                let held: Vec<(String,)> = tx
                    .fetch_all(
                        sqlx::query_as(
                            "SELECT permission_code FROM organization.member_permissions_v1 \
                             WHERE user_id = $1 AND membership_status = 'active' \
                               AND permission_code IN ('sale.read', 'sale.read_own')",
                        )
                        .bind(user_id),
                    )
                    .await?;
                let holds = |code: &str| held.iter().any(|(p,)| p == code);
                if !(holds("sale.read") || (holds("sale.read_own") && opener == user_id)) {
                    return Ok(Decision::Refuse {
                        code: "not_permitted",
                    });
                }

                let reprint_no: i32 = tx
                    .fetch_scalar(
                        sqlx::query_scalar(
                            "UPDATE retail.receipts SET reprint_count = reprint_count + 1 \
                             WHERE id = $1 RETURNING reprint_count",
                        )
                        .bind(receipt_id),
                    )
                    .await?;
                let printed_at: String = tx
                    .fetch_scalar(
                        sqlx::query_scalar(
                            "INSERT INTO retail.receipt_reprints \
                             (id, organization_id, receipt_id, reprint_no, till_id, \
                              printed_by_user_id, device_ref, cashier_session_ref, printed_at) \
                             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, clock_timestamp()) \
                             RETURNING to_char(printed_at AT TIME ZONE 'UTC', \
                                               'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"')",
                        )
                        .bind(new_id())
                        .bind(tx.organization_id().as_uuid())
                        .bind(receipt_id)
                        .bind(reprint_no)
                        .bind(device_till)
                        .bind(user_id)
                        .bind(device_id)
                        .bind(cashier_session),
                    )
                    .await?;
                let till_code: String = tx
                    .fetch_scalar(
                        sqlx::query_scalar("SELECT code FROM retail.tills WHERE id = $1")
                            .bind(device_till),
                    )
                    .await?;
                let text: String = tx
                    .fetch_scalar(sqlx::query_scalar(receipt_json!()).bind(&number))
                    .await?;
                let mut result = parse(&text)?;
                result["reprint"] = json!({
                    "reprint_no": reprint_no,
                    "printed_at": printed_at,
                    "till_id": device_till,
                    "till_code": till_code,
                });
                Ok(Decision::Commit {
                    result,
                    audit: Audit::new("reprint_receipt", "receipt", receipt_id),
                    events: vec![],
                })
            })
        },
    )
    .await
}
