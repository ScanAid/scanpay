//! Refunds of a paid Restaurant bill (04 §8.4; V5; POS-14, POS-15): pure
//! rules. A refund names dishes of the bill and how many of each; the cash
//! paid back is what they cost on it, never past the cash the bill kept less
//! its other refunds. The refusals are a cash refund's (`domain/refund.rs`).
//! The database enforces the same rules under lock (migration
//! `20270104000014`).

use crate::domain::refund::{RefundRefusal, ReturnLine, check_return_lines};

/// One dish going back: the bill's line number, and how many.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RefundedDish {
    pub line_no: u16,
    pub quantity: u32,
}

/// Checks a refund's dishes as a return's lines are checked: at least one,
/// not too many, each line once, each quantity within a line's.
pub fn check_refunded_dishes(dishes: &[RefundedDish]) -> Result<(), RefundRefusal> {
    let lines: Vec<ReturnLine> = dishes
        .iter()
        .map(|dish| ReturnLine {
            line_no: dish.line_no,
            quantity: dish.quantity,
            restock: false,
        })
        .collect();
    check_return_lines(&lines)
}

/// What `asked` more of a dish at `unit_price` is worth, given how many were
/// `billed` and how many other refunds that weren't rejected already hold.
pub fn dish_refund_value(
    unit_price: i64,
    billed: i64,
    refunded: i64,
    asked: u32,
) -> Result<i64, RefundRefusal> {
    let asked = i64::from(asked);
    match refunded.checked_add(asked) {
        Some(total) if total <= billed => unit_price
            .checked_mul(asked)
            .ok_or(RefundRefusal::ExceedsReturnable),
        _ => Err(RefundRefusal::ExceedsReturnable),
    }
}

/// The cash to pay back for dishes worth `value`: all of it, or what is left
/// of the cash the bill `kept` after the `taken` by its other refunds that
/// weren't rejected. Nothing left is refused: what was paid by card or mobile
/// money is refunded outside Scanpay (V25).
///
/// The amount is fixed once asked for, and the dishes are used up. So while
/// `undecided` (the part of `taken` still waiting for a manager) is what cuts
/// it short, it is refused until they decide: a rejection frees that cash.
pub fn bill_refund_amount(
    value: i64,
    kept: i64,
    taken: i64,
    undecided: i64,
) -> Result<i64, RefundRefusal> {
    let left = kept.saturating_sub(taken);
    let amount = value.min(left);
    if amount < value.min(left.saturating_add(undecided)) {
        return Err(RefundRefusal::OtherRefundPending);
    }
    if amount > 0 {
        Ok(amount)
    } else {
        Err(RefundRefusal::ExceedsCashPaid)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pos14_a_refund_names_each_dish_once_and_at_least_one() {
        let dish = |line_no, quantity| RefundedDish { line_no, quantity };
        assert_eq!(check_refunded_dishes(&[dish(1, 1), dish(2, 3)]), Ok(()));
        for (dishes, refusal) in [
            (vec![], RefundRefusal::EmptyReturn),
            (vec![dish(1, 0)], RefundRefusal::QuantityInvalid),
            (vec![dish(1, 1), dish(1, 1)], RefundRefusal::DuplicateLine),
            (vec![dish(1, 1); 201], RefundRefusal::TooManyLines),
        ] {
            assert_eq!(check_refunded_dishes(&dishes), Err(refusal));
        }
    }

    #[test]
    fn pos14_no_dish_goes_back_more_often_than_it_was_billed() {
        assert_eq!(dish_refund_value(1_500, 3, 1, 2), Ok(3_000));
        for (billed, refunded, asked) in [(3, 2, 2), (3, 3, 1), (i64::MAX, i64::MAX, 1)] {
            assert_eq!(
                dish_refund_value(1_500, billed, refunded, asked),
                Err(RefundRefusal::ExceedsReturnable)
            );
        }
    }

    #[test]
    fn pos15_a_refund_is_the_dishes_price_within_the_cash_kept() {
        assert_eq!(bill_refund_amount(2_500, 5_500, 0, 0), Ok(2_500));
        assert_eq!(bill_refund_amount(2_500, 5_500, 4_000, 0), Ok(1_500));
        for (kept, taken) in [(0, 0), (2_000, 2_000), (2_000, 2_001)] {
            assert_eq!(
                bill_refund_amount(2_500, kept, taken, 0),
                Err(RefundRefusal::ExceedsCashPaid)
            );
        }
    }

    #[test]
    fn pos15_a_refund_is_never_cut_short_by_one_that_may_be_rejected() {
        // K30 kept, another refund of K20 waiting: K10 is left for a K25 dish.
        for (kept, taken, undecided) in [(3_000, 2_000, 2_000), (2_000, 2_000, 500)] {
            assert_eq!(
                bill_refund_amount(2_500, kept, taken, undecided),
                Err(RefundRefusal::OtherRefundPending)
            );
        }
        // It fits beside the other, or the other is decided.
        assert_eq!(bill_refund_amount(1_000, 3_000, 2_000, 2_000), Ok(1_000));
        assert_eq!(bill_refund_amount(2_500, 3_000, 2_000, 0), Ok(1_000));
    }
}
