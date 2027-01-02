//! Returns and cash refunds (Phase 2; POS-14, POS-15; decided by Mwapsam
//! 19 Dec 2026): pure rules. A return names a completed sale's lines and
//! quantities and never returns more than was sold; a cash refund names one
//! return and never exceeds its value less its other refunds that weren't
//! rejected; a refund is decided once (workflow's approval), then paid out
//! once. The database enforces the same rules under lock (migration
//! `20261219000006`).

use crate::domain::sale::{MAX_LINES, MAX_QUANTITY, SaleRefusal, SaleState, void_reason};

/// Why a return or refund command is refused. The codes are part of the API
/// contract (05 §2, `POST /v1/returns`, `POST /v1/cash-refunds`,
/// `POST /v1/cash-refunds/{id}/execute`); never change one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum RefundRefusal {
    #[error("a return needs at least one line")]
    EmptyReturn,
    #[error("a return has at most 200 lines")]
    TooManyLines,
    #[error("each line needs a quantity of 1 to 9,999")]
    QuantityInvalid,
    #[error("a sale line appears twice")]
    DuplicateLine,
    #[error("a return needs a reason")]
    ReasonRequired,
    #[error("a reason is at most 200 characters")]
    ReasonTooLong,
    #[error("a reason can't contain control characters")]
    ReasonInvalid,
    #[error("only a completed sale can be returned")]
    SaleNotCompleted,
    #[error("more would come back than was sold")]
    ExceedsReturnable,
    #[error("the refund would exceed what the return is worth")]
    ExceedsRefundable,
    #[error("the refund would exceed the cash the sale kept")]
    ExceedsCashPaid,
    #[error("another refund that isn't decided yet holds cash this one needs")]
    OtherRefundPending,
    #[error("the refund is not authorized")]
    RefundNotAuthorized,
    #[error("the refund has already been decided")]
    RefundNotRequested,
    #[error("a refund is more than zero")]
    AmountInvalid,
    #[error("the till doesn't hold enough cash for this refund")]
    InsufficientCash,
}

impl RefundRefusal {
    /// Stable machine-readable code returned by the API.
    pub fn code(&self) -> &'static str {
        match self {
            Self::EmptyReturn => "empty_return",
            Self::TooManyLines => "too_many_lines",
            Self::QuantityInvalid => "quantity_invalid",
            Self::DuplicateLine => "duplicate_line",
            Self::ReasonRequired => "reason_required",
            Self::ReasonTooLong => "reason_too_long",
            Self::ReasonInvalid => "reason_invalid",
            Self::SaleNotCompleted => "sale_not_completed",
            Self::ExceedsReturnable => "exceeds_returnable",
            Self::ExceedsRefundable => "exceeds_refundable",
            Self::ExceedsCashPaid => "exceeds_cash_paid",
            Self::OtherRefundPending => "other_refund_pending",
            Self::RefundNotAuthorized => "refund_not_authorized",
            Self::RefundNotRequested => "refund_not_requested",
            Self::AmountInvalid => "amount_invalid",
            Self::InsufficientCash => "insufficient_cash",
        }
    }
}

/// One line coming back: the sale's line number, how many, and whether they
/// go back on the shelf (POS-13; otherwise stock is unchanged).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReturnLine {
    pub line_no: u16,
    pub quantity: u32,
    pub restock: bool,
}

/// Checks a return's lines: 1 to [`MAX_LINES`], each sale line at most once,
/// each quantity 1 to [`MAX_QUANTITY`].
pub fn check_return_lines(lines: &[ReturnLine]) -> Result<(), RefundRefusal> {
    if lines.is_empty() {
        return Err(RefundRefusal::EmptyReturn);
    }
    if lines.len() > MAX_LINES {
        return Err(RefundRefusal::TooManyLines);
    }
    if lines
        .iter()
        .any(|l| !(1..=MAX_QUANTITY).contains(&l.quantity))
    {
        return Err(RefundRefusal::QuantityInvalid);
    }
    let mut seen = std::collections::BTreeSet::new();
    if !lines.iter().all(|l| seen.insert(l.line_no)) {
        return Err(RefundRefusal::DuplicateLine);
    }
    Ok(())
}

/// A return reason, trimmed, by the same rules as a void reason.
pub fn return_reason(raw: &str) -> Result<String, RefundRefusal> {
    void_reason(raw).map_err(|e| match e {
        SaleRefusal::ReasonTooLong => RefundRefusal::ReasonTooLong,
        SaleRefusal::ReasonInvalid => RefundRefusal::ReasonInvalid,
        _ => RefundRefusal::ReasonRequired,
    })
}

/// Whether `asked` more of a line may come back, given the sale's state, the
/// quantity `sold` and what earlier returns `returned`.
pub fn returnable(
    state: SaleState,
    sold: u32,
    returned: u32,
    asked: u32,
) -> Result<(), RefundRefusal> {
    if state != SaleState::Completed {
        return Err(RefundRefusal::SaleNotCompleted);
    }
    match returned.checked_add(asked) {
        Some(total) if total <= sold => Ok(()),
        _ => Err(RefundRefusal::ExceedsReturnable),
    }
}

/// Whether a refund of `asked` fits a return worth `worth`, whose refunds
/// that weren't rejected already take `taken` (all in minor units).
pub fn refundable(worth: i64, taken: i64, asked: i64) -> Result<(), RefundRefusal> {
    match taken.checked_add(asked) {
        Some(total) if asked > 0 && total <= worth => Ok(()),
        _ => Err(RefundRefusal::ExceedsRefundable),
    }
}

/// Whether a cash refund of `asked` fits what a sale kept in cash (`kept`:
/// its cash tenders applied) after the cash refunds its returns already take
/// (`taken`, those not rejected). The part of a sale paid by a recorded
/// tender is refunded outside Scanpay (V25), so the till never pays out cash
/// it didn't take.
pub fn cash_refundable(kept: i64, taken: i64, asked: i64) -> Result<(), RefundRefusal> {
    match taken.checked_add(asked) {
        Some(total) if total <= kept => Ok(()),
        _ => Err(RefundRefusal::ExceedsCashPaid),
    }
}

/// Whether a payout of `amount` leaves the till session's expected cash
/// (`expected`, before the payout) at zero or more. Checked under the
/// session's lock, so concurrent payouts can't both spend the same cash.
pub fn payable_from(expected: i64, amount: i64) -> Result<(), RefundRefusal> {
    if expected >= amount {
        Ok(())
    } else {
        Err(RefundRefusal::InsufficientCash)
    }
}

/// A refund asks for more than zero.
pub fn refund_amount(minor: i64) -> Result<(), RefundRefusal> {
    if minor > 0 {
        Ok(())
    } else {
        Err(RefundRefusal::AmountInvalid)
    }
}

/// A cash refund's state (04 §8.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefundState {
    Requested,
    Authorized,
    Rejected,
    Executed,
}

impl RefundState {
    /// The stored name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Requested => "requested",
            Self::Authorized => "authorized",
            Self::Rejected => "rejected",
            Self::Executed => "executed",
        }
    }

    /// Parses a stored name.
    pub fn parse(text: &str) -> Option<Self> {
        [
            Self::Requested,
            Self::Authorized,
            Self::Rejected,
            Self::Executed,
        ]
        .into_iter()
        .find(|s| s.as_str() == text)
    }

    /// workflow's decision: a requested refund becomes authorized or
    /// rejected, once.
    pub fn decide(self, approved: bool) -> Result<Self, RefundRefusal> {
        match (self, approved) {
            (Self::Requested, true) => Ok(Self::Authorized),
            (Self::Requested, false) => Ok(Self::Rejected),
            _ => Err(RefundRefusal::RefundNotRequested),
        }
    }

    /// Paying out: only an authorized refund, once.
    pub fn execute(self) -> Result<Self, RefundRefusal> {
        match self {
            Self::Authorized => Ok(Self::Executed),
            _ => Err(RefundRefusal::RefundNotAuthorized),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(line_no: u16, quantity: u32) -> ReturnLine {
        ReturnLine {
            line_no,
            quantity,
            restock: false,
        }
    }

    #[test]
    fn refusal_codes_are_stable() {
        let codes = [
            (RefundRefusal::EmptyReturn, "empty_return"),
            (RefundRefusal::TooManyLines, "too_many_lines"),
            (RefundRefusal::QuantityInvalid, "quantity_invalid"),
            (RefundRefusal::DuplicateLine, "duplicate_line"),
            (RefundRefusal::ReasonRequired, "reason_required"),
            (RefundRefusal::ReasonTooLong, "reason_too_long"),
            (RefundRefusal::ReasonInvalid, "reason_invalid"),
            (RefundRefusal::SaleNotCompleted, "sale_not_completed"),
            (RefundRefusal::ExceedsReturnable, "exceeds_returnable"),
            (RefundRefusal::ExceedsRefundable, "exceeds_refundable"),
            (RefundRefusal::ExceedsCashPaid, "exceeds_cash_paid"),
            (RefundRefusal::OtherRefundPending, "other_refund_pending"),
            (RefundRefusal::RefundNotAuthorized, "refund_not_authorized"),
            (RefundRefusal::RefundNotRequested, "refund_not_requested"),
            (RefundRefusal::AmountInvalid, "amount_invalid"),
        ];
        for (refusal, code) in codes {
            assert_eq!(refusal.code(), code);
        }
    }

    #[test]
    fn a_return_has_one_to_200_distinct_lines_of_sensible_quantities() {
        assert_eq!(check_return_lines(&[]), Err(RefundRefusal::EmptyReturn));
        let many: Vec<ReturnLine> = (1..=201).map(|n| line(n, 1)).collect();
        assert_eq!(check_return_lines(&many), Err(RefundRefusal::TooManyLines));
        assert_eq!(check_return_lines(&many[..200]), Ok(()));
        for quantity in [0, 10_000] {
            assert_eq!(
                check_return_lines(&[line(1, quantity)]),
                Err(RefundRefusal::QuantityInvalid)
            );
        }
        assert_eq!(
            check_return_lines(&[line(1, 1), line(2, 1), line(1, 2)]),
            Err(RefundRefusal::DuplicateLine)
        );
        assert_eq!(check_return_lines(&[line(3, 9_999)]), Ok(()));
    }

    #[test]
    fn a_return_reason_follows_the_void_reason_rules() {
        assert_eq!(return_reason("  Damaged "), Ok("Damaged".to_owned()));
        assert_eq!(return_reason("  "), Err(RefundRefusal::ReasonRequired));
        assert_eq!(
            return_reason(&"x".repeat(201)),
            Err(RefundRefusal::ReasonTooLong)
        );
        assert_eq!(return_reason("a\nb"), Err(RefundRefusal::ReasonInvalid));
    }

    #[test]
    fn pos14_only_a_completed_sale_returns_and_never_more_than_was_sold() {
        for state in [SaleState::Open, SaleState::Voided] {
            assert_eq!(
                returnable(state, 2, 0, 1),
                Err(RefundRefusal::SaleNotCompleted)
            );
        }
        assert_eq!(returnable(SaleState::Completed, 2, 0, 2), Ok(()));
        assert_eq!(returnable(SaleState::Completed, 2, 1, 1), Ok(()));
        assert_eq!(
            returnable(SaleState::Completed, 2, 1, 2),
            Err(RefundRefusal::ExceedsReturnable)
        );
        assert_eq!(
            returnable(SaleState::Completed, 2, 2, 1),
            Err(RefundRefusal::ExceedsReturnable)
        );
    }

    #[test]
    fn pos15_refunds_never_exceed_what_the_return_is_worth() {
        assert_eq!(refundable(1_500, 0, 1_500), Ok(()));
        // V25: cash goes back only up to the cash the sale kept, counting
        // every earlier cash refund of any of its returns.
        assert_eq!(cash_refundable(6_000, 0, 6_000), Ok(()));
        assert_eq!(cash_refundable(6_000, 2_500, 3_500), Ok(()));
        assert_eq!(
            cash_refundable(6_000, 2_500, 3_501),
            Err(RefundRefusal::ExceedsCashPaid)
        );
        assert_eq!(
            cash_refundable(0, 0, 1),
            Err(RefundRefusal::ExceedsCashPaid)
        );
        assert_eq!(
            cash_refundable(i64::MAX, i64::MAX, 1),
            Err(RefundRefusal::ExceedsCashPaid)
        );
        assert_eq!(refundable(1_500, 1_000, 500), Ok(()));
        assert_eq!(
            refundable(1_500, 1_000, 501),
            Err(RefundRefusal::ExceedsRefundable)
        );
        assert_eq!(
            refundable(1_500, 0, 1_501),
            Err(RefundRefusal::ExceedsRefundable)
        );
        assert_eq!(
            refundable(i64::MAX, i64::MAX, 1),
            Err(RefundRefusal::ExceedsRefundable),
            "no overflow"
        );
    }

    #[test]
    fn a_refund_amount_is_more_than_zero() {
        assert_eq!(refund_amount(0), Err(RefundRefusal::AmountInvalid));
        assert_eq!(refund_amount(-1), Err(RefundRefusal::AmountInvalid));
        assert_eq!(refund_amount(1), Ok(()));
    }

    #[test]
    fn a_payout_never_takes_more_cash_than_the_till_holds() {
        assert_eq!(payable_from(5_000, 5_000), Ok(()));
        assert_eq!(payable_from(5_000, 2_400), Ok(()));
        assert_eq!(
            payable_from(2_399, 2_400),
            Err(RefundRefusal::InsufficientCash)
        );
        assert_eq!(payable_from(0, 1), Err(RefundRefusal::InsufficientCash));
        assert_eq!(payable_from(-100, 1), Err(RefundRefusal::InsufficientCash));
        assert_eq!(RefundRefusal::InsufficientCash.code(), "insufficient_cash");
    }

    #[test]
    fn a_refund_is_decided_once_then_paid_out_once() {
        use RefundState::*;
        assert_eq!(Requested.decide(true), Ok(Authorized));
        assert_eq!(Requested.decide(false), Ok(Rejected));
        for decided in [Authorized, Rejected, Executed] {
            assert_eq!(decided.decide(true), Err(RefundRefusal::RefundNotRequested));
        }
        assert_eq!(Authorized.execute(), Ok(Executed));
        for not_authorized in [Requested, Rejected, Executed] {
            assert_eq!(
                not_authorized.execute(),
                Err(RefundRefusal::RefundNotAuthorized)
            );
        }
        for state in [Requested, Authorized, Rejected, Executed] {
            assert_eq!(RefundState::parse(state.as_str()), Some(state));
        }
        assert_eq!(RefundState::parse("abandoned"), None);
    }
}
