//! The product boundary (POS-26; 04 §8.4): every command of a product's
//! module first checks that the organization runs that product. The product
//! is read from `organization_product_v1`, the session's organization only,
//! and never from the request.

use scanpay_tx::{CommandTx, Decision, domain::Retail};
use scanpay_types::Product;

/// `None` when the organization runs `wanted`; otherwise the refusal
/// `product_not_enabled` for the command to return. An organization with no
/// stored product is refused too: the check fails closed.
pub async fn require_product(
    tx: &mut CommandTx<Retail>,
    wanted: Product,
) -> Result<Option<Decision>, sqlx::Error> {
    let runs: bool = tx
        .fetch_scalar(
            sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM organization.organization_product_v1 \
                 WHERE product = $1)",
            )
            .bind(wanted.as_str()),
        )
        .await?;
    Ok((!runs).then_some(Decision::Refuse {
        code: "product_not_enabled",
    }))
}

/// The read twin of [`require_product`], for a read that opens its own
/// `ReadTx`: `product_not_enabled` unless the organization runs `wanted`.
pub async fn require_product_for_read(
    tx: &mut scanpay_tx::ReadTx<Retail>,
    wanted: Product,
) -> Result<(), scanpay_tx::CommandError> {
    let runs: bool = tx
        .fetch_scalar(
            sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM organization.organization_product_v1 \
                 WHERE product = $1)",
            )
            .bind(wanted.as_str()),
        )
        .await?;
    if runs {
        Ok(())
    } else {
        Err(scanpay_tx::CommandError::Refused("product_not_enabled"))
    }
}
