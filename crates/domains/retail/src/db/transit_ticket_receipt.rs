//! Transit ticket sale receipts (04 §8.4; V2; POS-08, POS-09; decided by
//! Mwapsam 27 Dec 2026): a paid ticket sale's receipt, found by its number and
//! reprinted at a till terminal by the same rule as a sale's and a Restaurant
//! bill's. A member reads it with `sale.read`; at a till, `sale.read`, or
//! `sale.read_own` for a sale of a till session the cashier opened. A reprint
//! also needs `receipt.reprint`, is numbered per ticket sale under the sale's
//! row lock, and never makes a sale, a ticket or a number. These are
//! Transit's own commands, refused `product_not_enabled` for any other
//! product; Retail's `/v1/receipts` is left as it is.

use scanpay_tx::{
    Audit, Cashier, Command, CommandError, CommandTx, Completed, Decision, Fingerprint, ReadTx,
    domain::Retail,
};
use scanpay_types::{IdempotencyKey, Product, new_id};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use super::organization_product::{require_product, require_product_for_read};
use super::sale::SaleReader;
use super::transit_ticket::sale_json_text;

/// DEC-31: Owner, Manager and Cashier record reprints.
const REPRINT: &str = "receipt.reprint";
const READ: &str = "sale.read";

/// The paid ticket sale numbered `$1` and its till session's opener.
const BY_NUMBER: &str = "SELECT b.id, ts.opened_by_user_id FROM retail.transit_ticket_sales b \
     JOIN retail.till_sessions ts \
       ON ts.organization_id = b.organization_id AND ts.id = b.till_session_id \
     WHERE b.receipt_number = $1 AND b.status = 'paid'";

/// What a receipt adds to the ticket sale (`$1`): when it was issued, the
/// organization's trading name (else its legal name), the till, and how often
/// it has been reprinted. The trip, route and stops are on each ticket.
const RECEIPT_PARTS: &str = "SELECT json_build_object( \
       'issued_at', to_char(b.completed_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'), \
       'organization_name', (SELECT coalesce(o.trading_name, o.legal_name) \
                             FROM shared.organization_v1 o), \
       'till', json_build_object('till_id', t.id, 'code', t.code, 'name', t.name), \
       'reprint_count', (SELECT count(*) FROM retail.transit_ticket_sale_reprints p \
                         WHERE p.organization_id = b.organization_id AND p.sale_id = b.id) \
     )::text \
     FROM retail.transit_ticket_sales b \
     JOIN retail.tills t ON t.organization_id = b.organization_id AND t.id = b.till_id \
     WHERE b.id = $1";

fn parse(text: &str) -> Result<Value, sqlx::Error> {
    serde_json::from_str(text).map_err(|e| sqlx::Error::Decode(Box::new(e)))
}

/// The ticket sale as the API shows it, with the receipt's parts and
/// `reprint`.
fn receipt(sale: &str, parts: &str, reprint: Value) -> Result<Value, sqlx::Error> {
    let mut shown = parse(sale)?;
    let parts = parse(parts)?;
    if let (Some(shown), Some(parts)) = (shown.as_object_mut(), parts.as_object()) {
        shown.extend(parts.clone());
        shown.insert("reprint".into(), reprint);
    }
    Ok(shown)
}

/// Whether `user` may see a ticket sale whose till session `opener` opened:
/// `sale.read`, or `sale.read_own` for their own session.
const MAY_READ: &str = "SELECT EXISTS (SELECT 1 FROM organization.member_permissions_v1 \
     WHERE user_id = $1 AND membership_status = 'active' \
       AND (permission_code = 'sale.read' \
            OR (permission_code = 'sale.read_own' AND $1 = $2)))";

/// The receipt of the paid ticket sale numbered `number`, or `None` if there
/// is none the reader may see. A member needs `sale.read` (`not_permitted`).
/// Refused `product_not_enabled` outside Transit.
pub async fn read_ticket_receipt(
    pool: &PgPool,
    reader: SaleReader<'_>,
    number: &str,
) -> Result<Option<Value>, CommandError> {
    let (mut tx, terminal_user) = match reader {
        SaleReader::Member(signed_in) => (
            ReadTx::<Retail>::begin_member(pool, signed_in, Some(READ)).await?,
            None,
        ),
        SaleReader::Terminal(cashier) => (
            ReadTx::<Retail>::begin_pos(pool, cashier, None).await?,
            Some(cashier.user_id()),
        ),
    };
    require_product_for_read(&mut tx, Product::Transit).await?;
    let found: Option<(Uuid, Uuid)> = tx
        .fetch_optional(sqlx::query_as(BY_NUMBER).bind(number))
        .await?;
    let Some((sale, opener)) = found else {
        tx.finish().await?;
        return Ok(None);
    };
    if let Some(user) = terminal_user {
        let may: bool = tx
            .fetch_scalar(sqlx::query_scalar(MAY_READ).bind(user).bind(opener))
            .await?;
        if !may {
            tx.finish().await?;
            return Ok(None);
        }
    }
    let sale_text: String = tx
        .fetch_scalar(sqlx::query_scalar(sale_json_text()).bind(sale))
        .await?;
    let parts: String = tx
        .fetch_scalar(sqlx::query_scalar(RECEIPT_PARTS).bind(sale))
        .await?;
    tx.finish().await?;
    receipt(&sale_text, &parts, Value::Null)
        .map(Some)
        .map_err(CommandError::Database)
}

/// `reprint_ticket_receipt` (POS-09; V2): permission `receipt.reprint`, at a
/// till terminal, by a member who may read the receipt (`sale.read`, or
/// `sale.read_own` for a sale of a till session they opened;
/// `not_permitted`). `receipt_not_found` (no paid ticket sale has the number,
/// also another organization's) and `product_not_enabled`, stored. The till
/// needs no open session. Records who, when, which till and device, with the
/// sale's next reprint number, and returns the receipt with `reprint` filled
/// in. Audited, and a refusal is audited too.
pub async fn reprint_ticket_receipt(
    pool: &PgPool,
    cashier: &Cashier,
    key: IdempotencyKey,
    correlation_id: &str,
    number: &str,
) -> Result<Completed, CommandError> {
    let command = Command::new(
        "reprint_ticket_receipt",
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
                if let Some(refused) = require_product(tx, Product::Transit).await? {
                    return Ok(refused);
                }
                let found: Option<(Uuid, Uuid)> = tx
                    .fetch_optional(sqlx::query_as(BY_NUMBER).bind(&number))
                    .await?;
                let Some((sale, opener)) = found else {
                    return Ok(Decision::Refuse {
                        code: "receipt_not_found",
                    });
                };
                let may: bool = tx
                    .fetch_scalar(sqlx::query_scalar(MAY_READ).bind(user_id).bind(opener))
                    .await?;
                if !may {
                    return Ok(Decision::Refuse {
                        code: "not_permitted",
                    });
                }
                // The sale's row lock orders reprints of one sale, so two
                // at once take consecutive numbers.
                tx.execute(
                    sqlx::query(
                        "SELECT 1 FROM retail.transit_ticket_sales WHERE id = $1 FOR UPDATE",
                    )
                    .bind(sale),
                )
                .await?;
                let reprint_no: i32 = tx
                    .fetch_scalar(
                        sqlx::query_scalar(
                            "SELECT coalesce(max(reprint_no), 0) + 1 \
                             FROM retail.transit_ticket_sale_reprints WHERE sale_id = $1",
                        )
                        .bind(sale),
                    )
                    .await?;
                let printed_at: String = tx
                    .fetch_scalar(
                        sqlx::query_scalar(
                            "INSERT INTO retail.transit_ticket_sale_reprints \
                             (id, organization_id, sale_id, reprint_no, till_id, \
                              printed_by_user_id, device_ref, cashier_session_ref, printed_at) \
                             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, clock_timestamp()) \
                             RETURNING to_char(printed_at AT TIME ZONE 'UTC', \
                                               'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"')",
                        )
                        .bind(new_id())
                        .bind(tx.organization_id().as_uuid())
                        .bind(sale)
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
                let sale_text: String = tx
                    .fetch_scalar(sqlx::query_scalar(sale_json_text()).bind(sale))
                    .await?;
                let parts: String = tx
                    .fetch_scalar(sqlx::query_scalar(RECEIPT_PARTS).bind(sale))
                    .await?;
                let shown = receipt(
                    &sale_text,
                    &parts,
                    json!({
                        "reprint_no": reprint_no,
                        "printed_at": printed_at,
                        "till_code": till_code,
                    }),
                )?;
                Ok(Decision::Commit {
                    result: shown,
                    audit: Audit::new("reprint_ticket_receipt", "transit_ticket_sale", sale),
                    events: vec![],
                })
            })
        },
    )
    .await
}
