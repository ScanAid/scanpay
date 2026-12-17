//! A Phase 1 cash sale: payable amount, cash tender and void rules
//! (01 POS-02 to POS-06; 04 §8.4; V29 safe defaults; V20 decided by CR-V20).
//!
//! A sale is created open from its lines ([`payable`], snapshotted by the
//! caller), then either tendered ([`tender_cash`], which completes it) or
//! voided ([`void`]). The caller locks the sale row before either, so the
//! state passed in is current.
//!
//! The server computes every figure from its own prices; the client's figures
//! are only compared, never trusted (POS-04). No rounding: exact ngwee
//! (DEC-37 safe default).

use scanpay_types::{Money, ValidationError};

/// Why a sale command is refused. The codes are part of the API contract
/// (05 §2, `POST /v1/sales`, `POST /v1/sales/{id}/tenders` and
/// `POST /v1/sales/{id}/void`); never change one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum SaleRefusal {
    #[error("a sale needs at least one line")]
    EmptySale,
    #[error("each line needs a quantity of at least 1")]
    QuantityInvalid,
    #[error("a unit price can't be negative")]
    PriceInvalid,
    #[error("amounts are in different currencies")]
    CurrencyMismatch,
    #[error("amount is out of range")]
    AmountOutOfRange,
    #[error("the client's total differs from the server's")]
    TotalMismatch,
    #[error("the cash received is less than the amount payable")]
    Underpaid,
    #[error("the client's change differs from the server's")]
    ChangeMismatch,
    #[error("a sale with a tender can't be voided")]
    SaleHasTender,
    #[error("a void needs a reason")]
    ReasonRequired,
    #[error("the sale is not open")]
    SaleNotOpen,
}

impl SaleRefusal {
    /// Stable machine-readable code returned by the API.
    pub fn code(&self) -> &'static str {
        match self {
            Self::EmptySale => "empty_sale",
            Self::QuantityInvalid => "quantity_invalid",
            Self::PriceInvalid => "price_invalid",
            Self::CurrencyMismatch => "currency_mismatch",
            Self::AmountOutOfRange => "amount_out_of_range",
            Self::TotalMismatch => "total_mismatch",
            Self::Underpaid => "underpaid",
            Self::ChangeMismatch => "change_mismatch",
            Self::SaleHasTender => "sale_has_tender",
            Self::ReasonRequired => "reason_required",
            Self::SaleNotOpen => "sale_not_open",
        }
    }
}

impl From<ValidationError> for SaleRefusal {
    fn from(e: ValidationError) -> Self {
        match e {
            ValidationError::CurrencyMismatch => Self::CurrencyMismatch,
            _ => Self::AmountOutOfRange,
        }
    }
}

/// One sale line, priced by the server from its catalogue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SaleLine {
    pub quantity: u32,
    pub unit_price: Money,
}

/// The amount payable: the sum of quantity × unit price over all lines.
pub fn payable(lines: &[SaleLine]) -> Result<Money, SaleRefusal> {
    let (first, rest) = lines.split_first().ok_or(SaleRefusal::EmptySale)?;
    let mut total = line_total(first)?;
    for line in rest {
        total = total.checked_add(line_total(line)?)?;
    }
    Ok(total)
}

fn line_total(line: &SaleLine) -> Result<Money, SaleRefusal> {
    if line.quantity == 0 {
        return Err(SaleRefusal::QuantityInvalid);
    }
    if line.unit_price.amount_minor() < 0 {
        return Err(SaleRefusal::PriceInvalid);
    }
    line.unit_price
        .amount_minor()
        .checked_mul(i64::from(line.quantity))
        .map(|amount| Money::new(amount, line.unit_price.currency()))
        .ok_or(SaleRefusal::AmountOutOfRange)
}

/// The single Phase 1 cash allocation (`tenders` row, origin `cash`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CashTender {
    pub received: Money,
    pub applied: Money,
    pub change: Money,
}

impl CashTender {
    /// Cash the till keeps: received − change − returned. Nothing is returned
    /// in Phase 1 (no partial tenders), so this equals the applied amount.
    pub fn net_retained(&self) -> Money {
        self.applied
    }
}

/// Applies cash to a payable amount. Overpayment is change, never applied.
pub fn settle_cash(payable: Money, received: Money) -> Result<CashTender, SaleRefusal> {
    let change = received.checked_sub(payable)?;
    if change.amount_minor() < 0 {
        return Err(SaleRefusal::Underpaid);
    }
    Ok(CashTender {
        received,
        applied: payable,
        change,
    })
}

/// The figures the client computed and sent with the tender.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClientFigures {
    pub payable: Money,
    pub cash_received: Money,
    pub change: Money,
}

/// A sale the server accepts as completed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompletedSale {
    pub payable: Money,
    pub tender: CashTender,
}

/// Tenders an open sale in cash and completes it (Phase 1: one tender that
/// covers the payable amount exactly). `payable` is the amount stored when
/// the sale was created, never recomputed from current prices.
pub fn tender_cash(
    state: SaleState,
    payable: Money,
    client: ClientFigures,
) -> Result<CompletedSale, SaleRefusal> {
    if state != SaleState::Open {
        return Err(SaleRefusal::SaleNotOpen);
    }
    if client.payable != payable {
        return Err(SaleRefusal::TotalMismatch);
    }
    let tender = settle_cash(payable, client.cash_received)?;
    if client.change != tender.change {
        return Err(SaleRefusal::ChangeMismatch);
    }
    Ok(CompletedSale { payable, tender })
}

/// Sale states (04 §8.4 `pos_sales.state`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SaleState {
    Open,
    Completed,
    Voided,
}

/// Voids an open sale with no tender (V20, CR-V20). The reason is free text
/// until a code list is needed; it must not be blank.
pub fn void(state: SaleState, has_tender: bool, reason: &str) -> Result<SaleState, SaleRefusal> {
    match state {
        SaleState::Completed => Err(SaleRefusal::SaleHasTender),
        SaleState::Voided => Err(SaleRefusal::SaleNotOpen),
        SaleState::Open if has_tender => Err(SaleRefusal::SaleHasTender),
        SaleState::Open if reason.trim().is_empty() => Err(SaleRefusal::ReasonRequired),
        SaleState::Open => Ok(SaleState::Voided),
    }
}

#[cfg(test)]
mod tests {
    use scanpay_types::Currency;

    use super::*;

    fn k(ngwee: i64) -> Money {
        Money::new(ngwee, Currency::Zmw)
    }

    fn line(quantity: u32, unit_price: i64) -> SaleLine {
        SaleLine {
            quantity,
            unit_price: k(unit_price),
        }
    }

    fn client(payable: i64, received: i64, change: i64) -> ClientFigures {
        ClientFigures {
            payable: k(payable),
            cash_received: k(received),
            change: k(change),
        }
    }

    #[test]
    fn payable_sums_quantity_times_price() {
        assert_eq!(payable(&[line(2, 2_500), line(1, 3_500)]), Ok(k(8_500)));
    }

    #[test]
    fn free_lines_are_allowed() {
        assert_eq!(payable(&[line(1, 0)]), Ok(k(0)));
    }

    #[test]
    fn empty_sale_is_refused() {
        assert_eq!(payable(&[]), Err(SaleRefusal::EmptySale));
    }

    #[test]
    fn zero_quantity_is_refused() {
        assert_eq!(
            payable(&[line(1, 100), line(0, 100)]),
            Err(SaleRefusal::QuantityInvalid)
        );
    }

    #[test]
    fn negative_price_is_refused() {
        assert_eq!(payable(&[line(1, -1)]), Err(SaleRefusal::PriceInvalid));
    }

    #[test]
    fn overflowing_total_is_refused() {
        assert_eq!(
            payable(&[line(u32::MAX, i64::MAX)]),
            Err(SaleRefusal::AmountOutOfRange)
        );
        assert_eq!(
            payable(&[line(1, i64::MAX), line(1, 1)]),
            Err(SaleRefusal::AmountOutOfRange)
        );
    }

    #[test]
    fn pos_03_overpayment_is_change_never_applied() {
        // 02 §6.2 example: goods K85, cash K100.
        let tender = settle_cash(k(8_500), k(10_000)).unwrap();
        assert_eq!(tender.applied, k(8_500));
        assert_eq!(tender.change, k(1_500));
        assert_eq!(tender.received, k(10_000));
        assert_eq!(tender.net_retained(), k(8_500));
    }

    #[test]
    fn exact_cash_gives_no_change() {
        let tender = settle_cash(k(8_500), k(8_500)).unwrap();
        assert_eq!(tender.change, k(0));
    }

    #[test]
    fn pos_04_underpaid_cash_is_refused() {
        assert_eq!(settle_cash(k(8_500), k(8_499)), Err(SaleRefusal::Underpaid));
    }

    #[test]
    fn pos_04_tender_completes_when_client_figures_match() {
        let sale = tender_cash(SaleState::Open, k(8_500), client(8_500, 10_000, 1_500)).unwrap();
        assert_eq!(sale.payable, k(8_500));
        assert_eq!(sale.tender.applied, k(8_500));
        assert_eq!(sale.tender.change, k(1_500));
    }

    #[test]
    fn p03_client_total_mismatch_is_refused() {
        assert_eq!(
            tender_cash(SaleState::Open, k(8_500), client(8_000, 10_000, 2_000)),
            Err(SaleRefusal::TotalMismatch)
        );
    }

    #[test]
    fn p03_client_change_mismatch_is_refused() {
        assert_eq!(
            tender_cash(SaleState::Open, k(8_500), client(8_500, 10_000, 2_000)),
            Err(SaleRefusal::ChangeMismatch)
        );
    }

    #[test]
    fn p04_underpaid_tender_is_refused() {
        assert_eq!(
            tender_cash(SaleState::Open, k(8_500), client(8_500, 8_000, 0)),
            Err(SaleRefusal::Underpaid)
        );
    }

    #[test]
    fn p16_tender_on_a_voided_sale_is_refused() {
        assert_eq!(
            tender_cash(SaleState::Voided, k(8_500), client(8_500, 8_500, 0)),
            Err(SaleRefusal::SaleNotOpen)
        );
    }

    #[test]
    fn tender_on_a_completed_sale_is_refused() {
        assert_eq!(
            tender_cash(SaleState::Completed, k(8_500), client(8_500, 8_500, 0)),
            Err(SaleRefusal::SaleNotOpen)
        );
    }

    /// The state is checked before the figures: a voided sale with wrong
    /// figures is still `sale_not_open`, so a racing loser gets one answer.
    #[test]
    fn state_is_checked_before_figures() {
        assert_eq!(
            tender_cash(SaleState::Voided, k(8_500), client(1, 0, 0)),
            Err(SaleRefusal::SaleNotOpen)
        );
    }

    #[test]
    fn pos_06_open_sale_without_tender_can_be_voided() {
        assert_eq!(
            void(SaleState::Open, false, "customer left"),
            Ok(SaleState::Voided)
        );
    }

    #[test]
    fn p05_void_after_tender_is_refused() {
        assert_eq!(
            void(SaleState::Open, true, "customer left"),
            Err(SaleRefusal::SaleHasTender)
        );
        assert_eq!(
            void(SaleState::Completed, true, "customer left"),
            Err(SaleRefusal::SaleHasTender)
        );
    }

    #[test]
    fn void_needs_a_reason() {
        for blank in ["", "   "] {
            assert_eq!(
                void(SaleState::Open, false, blank),
                Err(SaleRefusal::ReasonRequired)
            );
        }
    }

    #[test]
    fn voided_sale_cannot_be_voided_again() {
        assert_eq!(
            void(SaleState::Voided, false, "again"),
            Err(SaleRefusal::SaleNotOpen)
        );
    }

    #[test]
    fn refusal_codes_match_the_api_contract() {
        let expected = [
            (SaleRefusal::EmptySale, "empty_sale"),
            (SaleRefusal::QuantityInvalid, "quantity_invalid"),
            (SaleRefusal::PriceInvalid, "price_invalid"),
            (SaleRefusal::CurrencyMismatch, "currency_mismatch"),
            (SaleRefusal::AmountOutOfRange, "amount_out_of_range"),
            (SaleRefusal::TotalMismatch, "total_mismatch"),
            (SaleRefusal::Underpaid, "underpaid"),
            (SaleRefusal::ChangeMismatch, "change_mismatch"),
            (SaleRefusal::SaleHasTender, "sale_has_tender"),
            (SaleRefusal::ReasonRequired, "reason_required"),
            (SaleRefusal::SaleNotOpen, "sale_not_open"),
        ];
        for (refusal, code) in expected {
            assert_eq!(refusal.code(), code);
        }
    }
}
