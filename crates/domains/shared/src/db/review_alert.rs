//! Who to text when a cashier can't close their till because an offline sale
//! waits for review (slice 2f): the organization's Owners and Managers.

use scanpay_tx::{Cashier, CommandError, ReadTx, domain::Shared};
use scanpay_types::PhoneE164;
use sqlx::PgPool;

/// The phones of the active Owners and Managers of the organization whose
/// till `cashier` is at. Personal data: for sending only, never logged or
/// returned to a client.
pub async fn review_alert_phones(
    pool: &PgPool,
    cashier: &Cashier,
) -> Result<Vec<PhoneE164>, CommandError> {
    let mut tx = ReadTx::<Shared>::begin_pos(pool, cashier, None).await?;
    let phones: Vec<(String,)> = tx
        .fetch_all(sqlx::query_as(
            "SELECT p FROM shared.review_alert_phones() p",
        ))
        .await?;
    tx.finish().await?;
    phones
        .iter()
        .map(|(phone,)| {
            PhoneE164::parse(phone).map_err(|_| {
                CommandError::Database(sqlx::Error::Protocol("a stored phone is malformed".into()))
            })
        })
        .collect()
}
