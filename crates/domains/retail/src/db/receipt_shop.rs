//! Issuing a receipt number (04 §8.4; slice 2d): the next of the till's one
//! series, which every product's receipts share, with the shop's details as
//! they are now. They never change afterwards, so a reprint shows what the
//! receipt did.

use scanpay_tx::{CommandTx, domain::Retail};
use uuid::Uuid;

use crate::domain::sale::receipt_number;

/// The next number of the till's receipt series, under the till's lock, with
/// the business name, TPIN, branch phone and address in force recorded for it.
pub(super) async fn issue_receipt_number(
    tx: &mut CommandTx<Retail>,
    till: Uuid,
) -> Result<String, sqlx::Error> {
    let (till_code, seq): (String, i64) = tx
        .fetch_optional(
            sqlx::query_as(
                "SELECT code, next_receipt_seq FROM retail.tills WHERE id = $1 FOR UPDATE",
            )
            .bind(till),
        )
        .await?
        .ok_or_else(|| sqlx::Error::Protocol("a receipt's till is missing".into()))?;
    tx.execute(
        sqlx::query(
            "UPDATE retail.tills SET next_receipt_seq = next_receipt_seq + 1 WHERE id = $1",
        )
        .bind(till),
    )
    .await?;
    let number = receipt_number(&till_code, seq);
    tx.execute(
        sqlx::query(
            "INSERT INTO retail.receipt_shops \
             (organization_id, number, till_id, branch_ref, business_name, tpin, \
              branch_phone, branch_address, recorded_at) \
             SELECT t.organization_id, $2, t.id, t.branch_ref, s.business_name, s.tpin, \
                    s.branch_phone, s.branch_address, clock_timestamp() \
             FROM retail.tills t JOIN shared.receipt_shop_v1 s ON s.branch_id = t.branch_ref \
             WHERE t.id = $1",
        )
        .bind(till)
        .bind(&number),
    )
    .await?;
    Ok(number)
}

/// What a receipt shows of its shop, as members of its JSON object: `$number`
/// is the SQL for its number. A receipt issued before these were recorded
/// gives today's business name, as it always did, and the rest `null`.
macro_rules! shop_parts {
    ($number:literal) => {
        concat!(
            "'organization_name', coalesce( \
               (SELECT rs.business_name FROM retail.receipt_shops rs WHERE rs.number = ",
            $number,
            "), \
               (SELECT coalesce(o.trading_name, o.legal_name) FROM shared.organization_v1 o)), \
             'tpin', (SELECT rs.tpin FROM retail.receipt_shops rs WHERE rs.number = ",
            $number,
            "), \
             'branch_phone', (SELECT rs.branch_phone FROM retail.receipt_shops rs \
                              WHERE rs.number = ",
            $number,
            "), \
             'branch_address', (SELECT rs.branch_address FROM retail.receipt_shops rs \
                                WHERE rs.number = ",
            $number,
            "), "
        )
    };
}
pub(super) use shop_parts;
