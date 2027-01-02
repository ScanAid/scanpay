//! Restaurant bill receipts (04 §8.4; V5; POS-08, POS-09; decided by Mwapsam
//! 27 Dec 2026): a paid bill's receipt, found by its number and reprinted at a
//! till terminal by the same rule as a sale's receipt. A member reads it with
//! `sale.read`; at a till, `sale.read`, or `sale.read_own` for a bill of a till
//! session the cashier opened. A reprint also needs `receipt.reprint`, is
//! numbered per receipt under the bill's row lock, and never makes a bill or a
//! number. Retail's `/v1/receipts` is left as it is: these are Restaurant's
//! own commands, refused `product_not_enabled` for any other product.

use scanpay_tx::{
    Audit, Cashier, Command, CommandError, CommandTx, Completed, Decision, Fingerprint, ReadTx,
    domain::Retail,
};
use scanpay_types::{IdempotencyKey, Product, new_id};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use super::organization_product::{require_product, require_product_for_read};
use super::receipt_shop::shop_parts;
use super::restaurant_bill::bill_json_text;
use super::sale::SaleReader;

/// DEC-31: Owner, Manager and Cashier record reprints.
const REPRINT: &str = "receipt.reprint";
const READ: &str = "sale.read";

/// What a receipt number names.
#[derive(sqlx::FromRow)]
pub(super) struct Numbered {
    pub(super) bill: Uuid,
    /// Who opened the bill's till session.
    opener: Uuid,
    /// The share it is the receipt of (V32), if the bill was paid by shares.
    share: Option<Uuid>,
}

/// The bill whose receipt, or one of whose shares' receipts, is numbered
/// `$1`. A bill paid by shares carries its last share's number, so that
/// number names both.
pub(super) const BY_NUMBER: &str = "SELECT b.id AS bill, ts.opened_by_user_id AS opener, s.id AS share \
     FROM retail.restaurant_bills b \
     JOIN retail.till_sessions ts \
       ON ts.organization_id = b.organization_id AND ts.id = b.till_session_id \
     LEFT JOIN retail.restaurant_bill_shares s \
       ON s.organization_id = b.organization_id AND s.bill_id = b.id AND s.receipt_number = $1 \
     WHERE b.id = COALESCE( \
       (SELECT id FROM retail.restaurant_bills WHERE receipt_number = $1), \
       (SELECT bill_id FROM retail.restaurant_bill_shares WHERE receipt_number = $1))";

/// What a receipt numbered `$3` adds to the bill (`$1`), for its share `$2` if
/// it is one's: when it was issued, the shop's details as they were then
/// (slice 2d), the till, the order's
/// call number and table, and how often it has been reprinted.
const RECEIPT_PARTS: &str = concat!(
    "SELECT json_build_object( \
       'issued_at', to_char(b.completed_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'), \
       ",
    shop_parts!("$3"),
    "'till', json_build_object('till_id', t.id, 'code', t.code, 'name', t.name), \
       'call_number', ord.call_number, \
       'table', CASE WHEN tb.id IS NULL THEN NULL \
                     ELSE json_build_object('table_id', tb.id, 'name', tb.name) END, \
       'reprint_count', (SELECT count(*) FROM retail.restaurant_bill_reprints p \
                         WHERE p.organization_id = b.organization_id AND p.bill_id = b.id \
                           AND p.share_id IS NOT DISTINCT FROM $2) \
     )::text \
     FROM retail.restaurant_bills b \
     JOIN retail.tills t ON t.organization_id = b.organization_id AND t.id = b.till_id \
     JOIN retail.restaurant_orders ord \
       ON ord.organization_id = b.organization_id AND ord.id = b.order_id \
     LEFT JOIN retail.restaurant_tables tb \
       ON tb.organization_id = ord.organization_id AND tb.id = ord.table_id \
     WHERE b.id = $1"
);

fn parse(text: &str) -> Result<Value, sqlx::Error> {
    serde_json::from_str(text).map_err(|e| sqlx::Error::Decode(Box::new(e)))
}

/// The bill as the API shows it, with the receipt's parts, `reprint`, and
/// the share it is for, if any; a share's receipt is issued when it is paid.
fn receipt(
    bill: &str,
    parts: &str,
    share: Option<Uuid>,
    reprint: Value,
) -> Result<Value, sqlx::Error> {
    let mut shown = parse(bill)?;
    let parts = parse(parts)?;
    let share = share.map(|id| id.to_string()).and_then(|id| {
        let shares = shown["shares"].as_array()?;
        shares
            .iter()
            .find(|s| s["share_id"] == id.as_str())
            .cloned()
    });
    if let (Some(shown), Some(parts)) = (shown.as_object_mut(), parts.as_object()) {
        shown.extend(parts.clone());
        if let Some(share) = &share {
            shown.insert("issued_at".into(), share["paid_at"].clone());
        }
        shown.insert("share".into(), share.unwrap_or(Value::Null));
        shown.insert("reprint".into(), reprint);
    }
    Ok(shown)
}

/// Whether `user` may see a bill whose till session `opener` opened:
/// `sale.read`, or `sale.read_own` for their own session.
const MAY_READ: &str = "SELECT EXISTS (SELECT 1 FROM organization.member_permissions_v1 \
     WHERE user_id = $1 AND membership_status = 'active' \
       AND (permission_code = 'sale.read' \
            OR (permission_code = 'sale.read_own' AND $1 = $2)))";

/// The receipt numbered `number`, of a paid bill or of one paid share of a
/// bill (V32; the bill may still be open), or `None` if there is none
/// the reader may see. A member needs `sale.read` (`not_permitted`). Refused
/// `product_not_enabled` outside Restaurant.
pub async fn read_bill_receipt(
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
    require_product_for_read(&mut tx, Product::Restaurant).await?;
    let found: Option<Numbered> = tx
        .fetch_optional(sqlx::query_as(BY_NUMBER).bind(number))
        .await?;
    let Some(Numbered {
        bill,
        opener,
        share,
        ..
    }) = found
    else {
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
    let bill_text: String = tx
        .fetch_scalar(sqlx::query_scalar(bill_json_text()).bind(bill))
        .await?;
    let parts: String = tx
        .fetch_scalar(
            sqlx::query_scalar(RECEIPT_PARTS)
                .bind(bill)
                .bind(share)
                .bind(number),
        )
        .await?;
    tx.finish().await?;
    receipt(&bill_text, &parts, share, Value::Null)
        .map(Some)
        .map_err(CommandError::Database)
}

/// `reprint_bill_receipt` (POS-09; V5): permission `receipt.reprint`, at a
/// till terminal, by a member who may read the receipt (`sale.read`, or
/// `sale.read_own` for a bill of a till session they opened; `not_permitted`).
/// `receipt_not_found` (no paid bill has the number, also another
/// organization's), and `product_not_enabled`, stored. The till needs no open
/// session. Records who, when, which till and device, with the receipt's
/// next reprint number, and returns the receipt with `reprint` filled in.
/// Audited, and a refusal is audited too.
pub async fn reprint_bill_receipt(
    pool: &PgPool,
    cashier: &Cashier,
    key: IdempotencyKey,
    correlation_id: &str,
    number: &str,
) -> Result<Completed, CommandError> {
    let command = Command::new(
        "reprint_bill_receipt",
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
                if let Some(refused) = require_product(tx, Product::Restaurant).await? {
                    return Ok(refused);
                }
                let found: Option<Numbered> = tx
                    .fetch_optional(sqlx::query_as(BY_NUMBER).bind(&number))
                    .await?;
                let Some(Numbered {
                    bill,
                    opener,
                    share,
                }) = found
                else {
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
                // The bill's row lock orders reprints of one bill, so two at
                // once take consecutive numbers.
                tx.execute(
                    sqlx::query("SELECT 1 FROM retail.restaurant_bills WHERE id = $1 FOR UPDATE")
                        .bind(bill),
                )
                .await?;
                let reprint_no: i32 = tx
                    .fetch_scalar(
                        sqlx::query_scalar(
                            "SELECT coalesce(max(reprint_no), 0) + 1 \
                             FROM retail.restaurant_bill_reprints \
                             WHERE bill_id = $1 AND share_id IS NOT DISTINCT FROM $2",
                        )
                        .bind(bill)
                        .bind(share),
                    )
                    .await?;
                let printed_at: String = tx
                    .fetch_scalar(
                        sqlx::query_scalar(
                            "INSERT INTO retail.restaurant_bill_reprints \
                             (id, organization_id, bill_id, reprint_no, till_id, \
                              printed_by_user_id, device_ref, cashier_session_ref, printed_at, \
                              share_id) \
                             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, clock_timestamp(), $9) \
                             RETURNING to_char(printed_at AT TIME ZONE 'UTC', \
                                               'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"')",
                        )
                        .bind(new_id())
                        .bind(tx.organization_id().as_uuid())
                        .bind(bill)
                        .bind(reprint_no)
                        .bind(device_till)
                        .bind(user_id)
                        .bind(device_id)
                        .bind(cashier_session)
                        .bind(share),
                    )
                    .await?;
                let till_code: String = tx
                    .fetch_scalar(
                        sqlx::query_scalar("SELECT code FROM retail.tills WHERE id = $1")
                            .bind(device_till),
                    )
                    .await?;
                let bill_text: String = tx
                    .fetch_scalar(sqlx::query_scalar(bill_json_text()).bind(bill))
                    .await?;
                let parts: String = tx
                    .fetch_scalar(
                        sqlx::query_scalar(RECEIPT_PARTS)
                            .bind(bill)
                            .bind(share)
                            .bind(&number),
                    )
                    .await?;
                let shown = receipt(
                    &bill_text,
                    &parts,
                    share,
                    json!({
                        "reprint_no": reprint_no,
                        "printed_at": printed_at,
                        "till_code": till_code,
                    }),
                )?;
                // The audit says whose receipt it was.
                let audit = match share {
                    Some(share) => {
                        Audit::new("reprint_bill_receipt", "restaurant_bill_share", share)
                    }
                    None => Audit::new("reprint_bill_receipt", "restaurant_bill", bill),
                };
                Ok(Decision::Commit {
                    result: shown,
                    audit,
                    events: vec![],
                })
            })
        },
    )
    .await
}
