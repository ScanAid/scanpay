//! Restaurant bills (04 §8.4; V5, decided by Mwapsam 26 Dec 2026). A bill is
//! the money: it is produced from an open order, freezes the order's lines,
//! prices and tax, and is what tenders attach to. The tender that covers it
//! completes it (paid); before any tender it can be voided, which reopens
//! the order. A split (V5) makes one bill per part, by lines or into equal
//! parts, decided when the order is billed.
//!
//! Only the pure money helpers of a sale are reused (line totals, cash
//! change, the receipt number's shape); the bill's own states and refusals
//! are its own, as each industry module owns its lifecycle (04 §8.4).

use scanpay_types::{Money, ValidationError};

use super::sale::{
    self, MAX_TENDERS, RecordedMethod, SaleLine, SaleRefusal, Settlement, TenderIntent, TenderKind,
};

/// Why a bill command is refused. The codes are part of the API contract;
/// never change one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum BillRefusal {
    #[error("an order with no lines can't be billed")]
    OrderEmpty,
    #[error("the bill is not open")]
    BillNotOpen,
    #[error("a bill with a tender can't be voided")]
    BillHasTender,
    #[error("only the cashier who produced the bill, a Manager or an Owner may void it")]
    VoidNotAllowed,
    #[error("the client's total differs from the server's")]
    TotalMismatch,
    #[error("a tender amount must be more than zero")]
    TenderAmountInvalid,
    #[error("recorded and split tenders are not enabled")]
    RecordedTendersDisabled,
    #[error("a tender can't be more than what is left to pay")]
    AmountExceedsRemaining,
    #[error("a bill takes at most 10 tenders")]
    TooManyTenders,
    #[error("the cash received is less than the amount")]
    Underpaid,
    #[error("the client's change differs from the server's")]
    ChangeMismatch,
    #[error("amounts are in different currencies")]
    CurrencyMismatch,
    #[error("amount is out of range")]
    AmountOutOfRange,
    #[error("a void needs a reason")]
    ReasonRequired,
    #[error("a void reason is at most 200 characters")]
    ReasonTooLong,
    #[error("a void reason can't contain control characters")]
    ReasonInvalid,
    #[error("a split has 2 to 20 parts")]
    SplitPartsInvalid,
    #[error("an equal split can't make a part smaller than 1 ngwee")]
    SplitTooSmall,
    #[error("a split by lines places each live line of the order whole in exactly one part")]
    SplitLinesMismatch,
    #[error("part of a bill is paid by card or mobile money only")]
    SplitTenderNotAllowed,
    #[error("the bill is paid by its shares")]
    BillHasShares,
    #[error("a part of a split takes no shares")]
    BillAlreadySplit,
    #[error("an equal split is between 2 and 50 people")]
    SharePeopleInvalid,
    #[error("a share by dishes names 1 to 50 units, each once")]
    ShareItemsInvalid,
    #[error("the bill has no such unit of a dish")]
    ItemNotFound,
    #[error("someone is paying that dish already")]
    ItemTaken,
    #[error("no share by dishes once an equal share is paid")]
    SplitByItemsClosed,
    #[error("more is owed now than when the equal split was made")]
    SplitChanged,
    #[error("everything owed is already in a share")]
    NothingToShare,
    #[error("the bill's last share must take all that is left")]
    TooManyShares,
    #[error("the bill has no such share")]
    ShareNotFound,
    #[error("the share is paid or released")]
    ShareNotHeld,
    #[error("a stored bill status is not one this build knows")]
    StatusInvalid,
}

impl BillRefusal {
    /// The API refusal code, stable for clients. A stored status this build
    /// doesn't know is a server fault, never the caller's.
    pub fn code(self) -> &'static str {
        match self {
            Self::OrderEmpty => "order_empty",
            Self::BillNotOpen => "bill_not_open",
            Self::BillHasTender => "bill_has_tender",
            Self::VoidNotAllowed => "void_not_allowed",
            Self::TotalMismatch => "total_mismatch",
            Self::TenderAmountInvalid => "tender_amount_invalid",
            Self::RecordedTendersDisabled => "tender_kind_disabled",
            Self::AmountExceedsRemaining => "amount_exceeds_remaining",
            Self::TooManyTenders => "too_many_tenders",
            Self::Underpaid => "underpaid",
            Self::ChangeMismatch => "change_mismatch",
            Self::CurrencyMismatch => "currency_mismatch",
            Self::AmountOutOfRange => "amount_out_of_range",
            Self::ReasonRequired => "reason_required",
            Self::ReasonTooLong => "reason_too_long",
            Self::ReasonInvalid => "reason_invalid",
            Self::SplitPartsInvalid => "split_parts_invalid",
            Self::SplitTooSmall => "split_too_small",
            Self::SplitLinesMismatch => "split_lines_mismatch",
            Self::SplitTenderNotAllowed => "split_tender_not_allowed",
            Self::BillHasShares => "bill_has_shares",
            Self::BillAlreadySplit => "bill_already_split",
            Self::SharePeopleInvalid => "share_people_invalid",
            Self::ShareItemsInvalid => "share_items_invalid",
            Self::ItemNotFound => "item_not_found",
            Self::ItemTaken => "item_taken",
            Self::SplitByItemsClosed => "split_by_items_closed",
            Self::SplitChanged => "split_changed",
            Self::NothingToShare => "nothing_to_share",
            Self::TooManyShares => "too_many_shares",
            Self::ShareNotFound => "share_not_found",
            Self::ShareNotHeld => "share_not_held",
            Self::StatusInvalid => "internal_error",
        }
    }
}

impl From<ValidationError> for BillRefusal {
    fn from(e: ValidationError) -> Self {
        match e {
            ValidationError::CurrencyMismatch => Self::CurrencyMismatch,
            _ => Self::AmountOutOfRange,
        }
    }
}

/// The money helpers borrowed from a sale answer in a sale's codes; these
/// are the ones they can give.
impl From<SaleRefusal> for BillRefusal {
    fn from(e: SaleRefusal) -> Self {
        match e {
            SaleRefusal::EmptySale => Self::OrderEmpty,
            SaleRefusal::Underpaid => Self::Underpaid,
            SaleRefusal::CurrencyMismatch => Self::CurrencyMismatch,
            SaleRefusal::ReasonRequired => Self::ReasonRequired,
            SaleRefusal::ReasonTooLong => Self::ReasonTooLong,
            SaleRefusal::ReasonInvalid => Self::ReasonInvalid,
            _ => Self::AmountOutOfRange,
        }
    }
}

/// A bill's status: open until the tender that covers it makes it paid, or
/// voided before any tender. Paid and voided are final.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BillStatus {
    Open,
    Paid,
    Voided,
}

impl BillStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Paid => "paid",
            Self::Voided => "voided",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, BillRefusal> {
        match raw {
            "open" => Ok(Self::Open),
            "paid" => Ok(Self::Paid),
            "voided" => Ok(Self::Voided),
            _ => Err(BillRefusal::StatusInvalid),
        }
    }
}

/// What the server knows of a bill, read under its lock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BillBalance {
    pub status: BillStatus,
    pub total: Money,
    pub applied: Money,
    pub tenders: i64,
}

/// A bill's total: the sum of its frozen lines. An order with no live line
/// is `order_empty`.
pub fn bill_total(lines: &[SaleLine]) -> Result<Money, BillRefusal> {
    Ok(sale::payable(lines)?)
}

/// Settles one tender against an open bill, by a sale's rules (V25): cash
/// over the amount is change, an amount over what is left is refused, and
/// with `split_enabled` off only one cash tender for the whole bill is
/// accepted.
pub fn settle_bill_tender(
    balance: BillBalance,
    intent: TenderIntent,
    split_enabled: bool,
) -> Result<Settlement, BillRefusal> {
    if balance.status != BillStatus::Open {
        return Err(BillRefusal::BillNotOpen);
    }
    if intent.payable != balance.total {
        return Err(BillRefusal::TotalMismatch);
    }
    let remaining = balance.total.checked_sub(balance.applied)?;
    let amount = intent.amount.unwrap_or(remaining);
    if amount.amount_minor() <= 0 {
        return Err(BillRefusal::TenderAmountInvalid);
    }
    let whole = amount == remaining;
    if !split_enabled && !(whole && matches!(intent.kind, TenderKind::Cash { .. })) {
        return Err(BillRefusal::RecordedTendersDisabled);
    }
    if amount.amount_minor() > remaining.amount_minor() {
        return Err(BillRefusal::AmountExceedsRemaining);
    }
    if balance.tenders >= MAX_TENDERS {
        return Err(BillRefusal::TooManyTenders);
    }
    let zero = Money::new(0, balance.total.currency());
    let (received, change) = match intent.kind {
        TenderKind::Cash { received, change } => {
            let cash = sale::settle_cash(amount, received)?;
            if change != cash.change {
                return Err(BillRefusal::ChangeMismatch);
            }
            (cash.received, cash.change)
        }
        TenderKind::Recorded { .. } => (zero, zero),
    };
    Ok(Settlement {
        applied: amount,
        received,
        change,
        completes: whole,
    })
}

/// Part of a bill is paid by card or mobile money, which pay any amount to
/// the ngwee; cash, and any other method, pays a whole bill in one payment
/// (Mwapsam, 31 Dec 2026). A bill split the old way is finished by its own
/// rules, so this isn't asked of its parts.
pub fn check_part_tender(
    amount: Money,
    bill_total: Money,
    kind: &TenderKind,
) -> Result<(), BillRefusal> {
    let pays_any_amount = matches!(
        kind,
        TenderKind::Recorded {
            method: RecordedMethod::Card | RecordedMethod::MobileMoney,
            ..
        }
    );
    if amount != bill_total && !pays_any_amount {
        return Err(BillRefusal::SplitTenderNotAllowed);
    }
    Ok(())
}

/// A void reason, trimmed: not blank, at most 200 characters, no control
/// characters.
pub fn void_reason(raw: &str) -> Result<String, BillRefusal> {
    Ok(sale::void_reason(raw)?)
}

/// Only an open bill with no tender is voided, by the cashier who produced
/// it or by someone holding `till.manage` at its till.
pub fn check_may_void(
    status: BillStatus,
    tenders: i64,
    actor_is_producer: bool,
    actor_may_manage: bool,
) -> Result<(), BillRefusal> {
    if status != BillStatus::Open {
        return Err(BillRefusal::BillNotOpen);
    }
    if tenders > 0 {
        return Err(BillRefusal::BillHasTender);
    }
    if !(actor_is_producer || actor_may_manage) {
        return Err(BillRefusal::VoidNotAllowed);
    }
    Ok(())
}

/// How an order is split into bills (V5): into `n` equal parts, or by
/// lines, each part naming the line numbers it takes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BillSplit {
    Equal(usize),
    Lines(Vec<Vec<i16>>),
}

impl BillSplit {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Equal(_) => "equal",
            Self::Lines(_) => "lines",
        }
    }

    /// The split as its command fingerprint takes it: `equal|3`, or
    /// `lines|2;1,3` (parts in order, each part's lines as given).
    pub fn canonical(&self) -> String {
        match self {
            Self::Equal(parts) => format!("equal|{parts}"),
            Self::Lines(parts) => {
                let parts: Vec<String> = parts
                    .iter()
                    .map(|lines| {
                        lines
                            .iter()
                            .map(i16::to_string)
                            .collect::<Vec<_>>()
                            .join(",")
                    })
                    .collect();
                format!("lines|{}", parts.join(";"))
            }
        }
    }
}

/// The fewest and most parts a split may have (Mwapsam, 26 Dec 2026).
pub const MIN_PARTS: usize = 2;
pub const MAX_PARTS: usize = 20;

/// The parts of an equal split of `total` into `parts`: every part but the
/// last is the total divided by the parts, rounded down, and the last takes
/// the remainder. No part may be under 1 ngwee (`split_too_small`).
pub fn equal_parts(total: Money, parts: usize) -> Result<Vec<Money>, BillRefusal> {
    if !(MIN_PARTS..=MAX_PARTS).contains(&parts) {
        return Err(BillRefusal::SplitPartsInvalid);
    }
    let count = parts as i64;
    let base = total.amount_minor() / count;
    if base < 1 {
        return Err(BillRefusal::SplitTooSmall);
    }
    let last = total.amount_minor() - base * (count - 1);
    let mut amounts = vec![Money::new(base, total.currency()); parts - 1];
    amounts.push(Money::new(last, total.currency()));
    Ok(amounts)
}

/// Checks a split by lines: 2 to 20 parts, none empty, and every live line
/// of the order (`live`, by line number) in exactly one part.
pub fn check_line_parts(live: &[i16], parts: &[Vec<i16>]) -> Result<(), BillRefusal> {
    if !(MIN_PARTS..=MAX_PARTS).contains(&parts.len()) {
        return Err(BillRefusal::SplitPartsInvalid);
    }
    let mut placed: Vec<i16> = parts.iter().flatten().copied().collect();
    placed.sort_unstable();
    let mut expected = live.to_vec();
    expected.sort_unstable();
    if parts.iter().any(Vec::is_empty) || placed != expected {
        return Err(BillRefusal::SplitLinesMismatch);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use scanpay_types::Currency;

    use super::*;

    fn k(minor: i64) -> Money {
        Money::new(minor, Currency::Zmw)
    }

    fn line(quantity: u32, price: i64) -> SaleLine {
        SaleLine {
            quantity,
            unit_price: k(price),
        }
    }

    #[test]
    fn a_split_names_its_kind_and_fingerprints_its_parts_in_order() {
        assert_eq!(BillSplit::Equal(3).kind(), "equal");
        assert_eq!(BillSplit::Equal(3).canonical(), "equal|3");
        let lines = BillSplit::Lines(vec![vec![2], vec![1, 3]]);
        assert_eq!(lines.kind(), "lines");
        assert_eq!(lines.canonical(), "lines|2;1,3");
        assert_ne!(
            lines.canonical(),
            BillSplit::Lines(vec![vec![1, 3], vec![2]]).canonical()
        );
    }

    #[test]
    fn an_equal_split_puts_the_remainder_on_the_last_part() {
        assert_eq!(equal_parts(k(4501), 2), Ok(vec![k(2250), k(2251)]));
        assert_eq!(equal_parts(k(1000), 3), Ok(vec![k(333), k(333), k(334)]));
        assert_eq!(equal_parts(k(20), 20), Ok(vec![k(1); 20]));
    }

    #[test]
    fn an_equal_split_has_2_to_20_parts_of_at_least_1_ngwee() {
        assert_eq!(equal_parts(k(100), 1), Err(BillRefusal::SplitPartsInvalid));
        assert_eq!(equal_parts(k(100), 21), Err(BillRefusal::SplitPartsInvalid));
        assert_eq!(equal_parts(k(19), 20), Err(BillRefusal::SplitTooSmall));
    }

    #[test]
    fn a_split_by_lines_places_every_live_line_once() {
        assert_eq!(check_line_parts(&[1, 2, 4], &[vec![4, 1], vec![2]]), Ok(()));
        assert_eq!(
            check_line_parts(&[1, 2], &[vec![1, 2]]),
            Err(BillRefusal::SplitPartsInvalid)
        );
        assert_eq!(
            check_line_parts(&[1; 21].map(|_| 1), &vec![vec![1]; 21]),
            Err(BillRefusal::SplitPartsInvalid)
        );
        for parts in [
            vec![vec![1], vec![]],
            vec![vec![1], vec![1, 2]],
            vec![vec![1], vec![3]],
            vec![vec![1], vec![2, 2]],
        ] {
            assert_eq!(
                check_line_parts(&[1, 2], &parts),
                Err(BillRefusal::SplitLinesMismatch),
                "{parts:?}"
            );
        }
        assert_eq!(
            check_line_parts(&[1, 2, 3], &[vec![1], vec![2]]),
            Err(BillRefusal::SplitLinesMismatch),
            "line 3 is left out"
        );
    }

    fn open(total: i64, applied: i64, tenders: i64) -> BillBalance {
        BillBalance {
            status: BillStatus::Open,
            total: k(total),
            applied: k(applied),
            tenders,
        }
    }

    fn cash(payable: i64, amount: Option<i64>, received: i64, change: i64) -> TenderIntent {
        TenderIntent {
            payable: k(payable),
            amount: amount.map(k),
            kind: TenderKind::Cash {
                received: k(received),
                change: k(change),
            },
        }
    }

    fn recorded(payable: i64, amount: Option<i64>) -> TenderIntent {
        TenderIntent {
            payable: k(payable),
            amount: amount.map(k),
            kind: TenderKind::Recorded {
                method: RecordedMethod::Card,
                reference: None,
            },
        }
    }

    #[test]
    fn a_bill_status_round_trips_and_an_unknown_one_is_a_server_fault() {
        for status in [BillStatus::Open, BillStatus::Paid, BillStatus::Voided] {
            assert_eq!(BillStatus::parse(status.as_str()), Ok(status));
        }
        assert_eq!(BillStatus::parse("closed"), Err(BillRefusal::StatusInvalid));
        assert_eq!(BillRefusal::StatusInvalid.code(), "internal_error");
    }

    #[test]
    fn a_bill_totals_its_lines_and_an_empty_order_is_refused() {
        assert_eq!(bill_total(&[line(2, 1_500), line(1, 2_500)]), Ok(k(5_500)));
        assert_eq!(bill_total(&[]), Err(BillRefusal::OrderEmpty));
        assert_eq!(BillRefusal::OrderEmpty.code(), "order_empty");
    }

    #[test]
    fn one_cash_tender_for_the_whole_bill_completes_it_with_change() {
        let settled =
            settle_bill_tender(open(5_500, 0, 0), cash(5_500, None, 6_000, 500), false).unwrap();
        assert_eq!(settled.applied, k(5_500));
        assert_eq!(settled.received, k(6_000));
        assert_eq!(settled.change, k(500));
        assert!(settled.completes);
    }

    #[test]
    fn the_server_checks_the_clients_figures() {
        let wrong_total =
            settle_bill_tender(open(5_500, 0, 0), cash(5_000, None, 6_000, 1_000), false);
        assert_eq!(wrong_total, Err(BillRefusal::TotalMismatch));
        let wrong_change =
            settle_bill_tender(open(5_500, 0, 0), cash(5_500, None, 6_000, 400), false);
        assert_eq!(wrong_change, Err(BillRefusal::ChangeMismatch));
        let short = settle_bill_tender(open(5_500, 0, 0), cash(5_500, None, 5_000, 0), false);
        assert_eq!(short, Err(BillRefusal::Underpaid));
    }

    #[test]
    fn with_split_tenders_off_only_one_whole_cash_tender_is_accepted() {
        let part = settle_bill_tender(open(5_500, 0, 0), cash(5_500, Some(2_000), 2_000, 0), false);
        assert_eq!(part, Err(BillRefusal::RecordedTendersDisabled));
        let card = settle_bill_tender(open(5_500, 0, 0), recorded(5_500, None), false);
        assert_eq!(card, Err(BillRefusal::RecordedTendersDisabled));
        assert_eq!(
            BillRefusal::RecordedTendersDisabled.code(),
            "tender_kind_disabled"
        );
    }

    #[test]
    fn with_split_tenders_on_parts_add_up_and_the_last_one_completes() {
        let first =
            settle_bill_tender(open(5_500, 0, 0), recorded(5_500, Some(2_000)), true).unwrap();
        assert_eq!(first.applied, k(2_000));
        assert_eq!(first.received, k(0), "a recorded tender is never till cash");
        assert!(!first.completes);
        let last =
            settle_bill_tender(open(5_500, 2_000, 1), cash(5_500, None, 4_000, 500), true).unwrap();
        assert_eq!(last.applied, k(3_500));
        assert!(last.completes);
        let over = settle_bill_tender(open(5_500, 2_000, 1), recorded(5_500, Some(4_000)), true);
        assert_eq!(over, Err(BillRefusal::AmountExceedsRemaining));
        let zero = settle_bill_tender(open(5_500, 0, 0), recorded(5_500, Some(0)), true);
        assert_eq!(zero, Err(BillRefusal::TenderAmountInvalid));
        let many = settle_bill_tender(open(5_500, 100, 10), recorded(5_500, Some(100)), true);
        assert_eq!(many, Err(BillRefusal::TooManyTenders));
    }

    #[test]
    fn only_an_open_bill_takes_a_tender() {
        for status in [BillStatus::Paid, BillStatus::Voided] {
            let balance = BillBalance {
                status,
                ..open(5_500, 0, 0)
            };
            assert_eq!(
                settle_bill_tender(balance, cash(5_500, None, 5_500, 0), false),
                Err(BillRefusal::BillNotOpen)
            );
        }
    }

    #[test]
    fn a_void_reason_is_checked_like_a_sales() {
        assert_eq!(void_reason("  wrong table "), Ok("wrong table".to_owned()));
        assert_eq!(void_reason("  "), Err(BillRefusal::ReasonRequired));
        assert_eq!(
            void_reason(&"x".repeat(201)),
            Err(BillRefusal::ReasonTooLong)
        );
        assert_eq!(void_reason("a\u{7}b"), Err(BillRefusal::ReasonInvalid));
    }

    #[test]
    fn a_bill_is_voided_before_any_tender_by_its_producer_or_a_manager() {
        assert_eq!(check_may_void(BillStatus::Open, 0, true, false), Ok(()));
        assert_eq!(check_may_void(BillStatus::Open, 0, false, true), Ok(()));
        assert_eq!(
            check_may_void(BillStatus::Open, 0, false, false),
            Err(BillRefusal::VoidNotAllowed)
        );
        assert_eq!(
            check_may_void(BillStatus::Open, 1, true, true),
            Err(BillRefusal::BillHasTender)
        );
        for status in [BillStatus::Paid, BillStatus::Voided] {
            assert_eq!(
                check_may_void(status, 0, true, true),
                Err(BillRefusal::BillNotOpen)
            );
        }
        assert_eq!(BillRefusal::VoidNotAllowed.code(), "void_not_allowed");
        assert_eq!(BillRefusal::BillHasTender.code(), "bill_has_tender");
    }
}
