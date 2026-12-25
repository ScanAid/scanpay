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
use uuid::Uuid;

/// The most lines a sale may have, and the largest quantity on one line
/// (Proposed, 05 §2).
pub const MAX_LINES: usize = 200;
pub const MAX_QUANTITY: u32 = 9_999;
/// The largest payable amount: K10,000,000 (Proposed, 05 §2).
pub const PAYABLE_MAX: i64 = 1_000_000_000;
/// The longest void reason, in characters (Proposed, 05 §2).
pub const REASON_MAX: usize = 200;
/// How far a sale id's timestamp may be behind or ahead of the server clock
/// while online (decided 18 Dec 2026; Phase 3 widens it to V17's maximum
/// offline age).
pub const SALE_ID_MAX_AGE_MS: i64 = 10 * 60 * 1000;
pub const SALE_ID_MAX_AHEAD_MS: i64 = 2 * 60 * 1000;
/// The branch code on every receipt number until U6 (branches) is decided.
pub const BRANCH_CODE: &str = "B01";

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
    #[error("a sale has at most 200 lines")]
    TooManyLines,
    #[error("the sale id must be a UUID v7 made within the last few minutes")]
    SaleIdInvalid,
    #[error("a void reason is at most 200 characters")]
    ReasonTooLong,
    #[error("a void reason can't contain control characters")]
    ReasonInvalid,
    #[error("a tender can't be more than what is left to pay")]
    AmountExceedsRemaining,
    #[error("a tender amount must be more than zero")]
    TenderAmountInvalid,
    #[error("a sale takes at most 10 tenders")]
    TooManyTenders,
    #[error("a recorded tender's method is not one of the accepted ones")]
    MethodInvalid,
    #[error("a tender reference is 1 to 64 characters of plain text")]
    ReferenceInvalid,
    #[error("recorded and split tenders are not enabled")]
    RecordedTendersDisabled,
    #[error("a sale with a recorded tender can't be voided")]
    SaleHasRecordedTender,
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
            Self::TooManyLines => "too_many_lines",
            Self::SaleIdInvalid => "sale_id_invalid",
            Self::ReasonTooLong => "reason_too_long",
            Self::ReasonInvalid => "reason_invalid",
            Self::AmountExceedsRemaining => "amount_exceeds_remaining",
            Self::TenderAmountInvalid => "tender_amount_invalid",
            Self::TooManyTenders => "too_many_tenders",
            Self::MethodInvalid => "method_invalid",
            Self::ReferenceInvalid => "reference_invalid",
            Self::RecordedTendersDisabled => "tender_kind_disabled",
            Self::SaleHasRecordedTender => "sale_has_recorded_tender",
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

/// Checks a device-generated sale id: a UUID v7 whose timestamp is within
/// [`SALE_ID_MAX_AGE_MS`] before and [`SALE_ID_MAX_AHEAD_MS`] after `now_ms`,
/// the server's clock in Unix milliseconds.
pub fn check_sale_id(id: Uuid, now_ms: i64) -> Result<(), SaleRefusal> {
    if id.get_version_num() != 7 {
        return Err(SaleRefusal::SaleIdInvalid);
    }
    // The first 48 bits of a v7 id are its Unix time in milliseconds.
    let made_ms = i64::try_from(id.as_u128() >> 80).map_err(|_| SaleRefusal::SaleIdInvalid)?;
    let age = now_ms.saturating_sub(made_ms);
    if age > SALE_ID_MAX_AGE_MS || -age > SALE_ID_MAX_AHEAD_MS {
        return Err(SaleRefusal::SaleIdInvalid);
    }
    Ok(())
}

/// Checks the shape of a sale's lines, given as quantities: 1 to
/// [`MAX_LINES`] lines, each quantity 1 to [`MAX_QUANTITY`].
pub fn check_lines(quantities: &[u32]) -> Result<(), SaleRefusal> {
    if quantities.is_empty() {
        return Err(SaleRefusal::EmptySale);
    }
    if quantities.len() > MAX_LINES {
        return Err(SaleRefusal::TooManyLines);
    }
    if quantities.iter().any(|q| !(1..=MAX_QUANTITY).contains(q)) {
        return Err(SaleRefusal::QuantityInvalid);
    }
    Ok(())
}

/// A void reason, trimmed: not blank, at most [`REASON_MAX`] characters, no
/// control characters.
pub fn void_reason(raw: &str) -> Result<String, SaleRefusal> {
    let reason = raw.trim();
    if reason.is_empty() {
        return Err(SaleRefusal::ReasonRequired);
    }
    if reason.chars().count() > REASON_MAX {
        return Err(SaleRefusal::ReasonTooLong);
    }
    if reason.chars().any(char::is_control) {
        return Err(SaleRefusal::ReasonInvalid);
    }
    Ok(reason.to_owned())
}

/// A receipt number: branch, till code and the till's sequence, at least six
/// digits (V28's safe default, for example `B01-T03-000123`).
pub fn receipt_number(till_code: &str, seq: i64) -> String {
    format!("{BRANCH_CODE}-{till_code}-{seq:06}")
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
    if total.amount_minor() > PAYABLE_MAX {
        return Err(SaleRefusal::AmountOutOfRange);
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

/// The most tenders one sale takes (V25, Proposed, 05 §2).
pub const MAX_TENDERS: i64 = 10;
/// The longest tender reference, in characters (V25, Proposed, 05 §2).
pub const REFERENCE_MAX: usize = 64;

/// How a cashier says a customer paid outside Scanpay (V25, decided 23 Dec
/// 2026): a claim, never verified by Scanpay and never till cash.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordedMethod {
    MobileMoney,
    Card,
    BankTransfer,
    Other,
}

impl RecordedMethod {
    pub fn parse(text: &str) -> Result<Self, SaleRefusal> {
        match text {
            "mobile_money" => Ok(Self::MobileMoney),
            "card" => Ok(Self::Card),
            "bank_transfer" => Ok(Self::BankTransfer),
            "other" => Ok(Self::Other),
            _ => Err(SaleRefusal::MethodInvalid),
        }
    }

    /// The method as `tenders.method` stores it.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::MobileMoney => "mobile_money",
            Self::Card => "card",
            Self::BankTransfer => "bank_transfer",
            Self::Other => "other",
        }
    }
}

/// A recorded tender's external reference: trimmed, 1 to 64 characters, no
/// control characters.
pub fn tender_reference(raw: &str) -> Result<String, SaleRefusal> {
    let text = raw.trim();
    if text.is_empty() || text.chars().count() > REFERENCE_MAX || text.chars().any(char::is_control)
    {
        return Err(SaleRefusal::ReferenceInvalid);
    }
    Ok(text.to_owned())
}

/// Cash applied to an amount, with what was handed over and the change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CashTender {
    pub received: Money,
    pub applied: Money,
    pub change: Money,
}

/// Applies cash to an amount. Overpayment is change, never applied.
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

/// The figures the client computed and sent with a whole cash tender.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClientFigures {
    pub payable: Money,
    pub cash_received: Money,
    pub change: Money,
}

/// What the server knows of a sale, read under its lock: its state, what it
/// charged, what its tenders already cover, and how many there are.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Balance {
    pub state: SaleState,
    pub payable: Money,
    pub applied: Money,
    pub tenders: i64,
}

/// What a tender request asks for. `amount` is the part of the sale it
/// covers; none means everything that is left.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TenderIntent {
    /// The total the client believes it is paying, compared never trusted.
    pub payable: Money,
    pub amount: Option<Money>,
    pub kind: TenderKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TenderKind {
    /// Cash the till takes: the client's received and change figures.
    Cash { received: Money, change: Money },
    /// A payment the cashier records as made outside Scanpay.
    Recorded {
        method: RecordedMethod,
        reference: Option<String>,
    },
}

/// A tender the server accepts. `received` and `change` are cash figures
/// and zero for a recorded tender, which never enters till cash.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Settlement {
    pub applied: Money,
    pub received: Money,
    pub change: Money,
    /// True when this tender covers everything left, so the sale completes.
    pub completes: bool,
}

/// Settles one tender against an open sale (V25; POS-03, POS-04, POS-20).
/// Overpaying a sale is never allowed: cash over the amount is change, and
/// an amount over what is left is refused. With `split_enabled` off, only
/// today's call is accepted: one cash tender for the whole amount.
/// `balance` is read after the sale row is locked, so it is current.
pub fn settle_tender(
    balance: Balance,
    intent: TenderIntent,
    split_enabled: bool,
) -> Result<Settlement, SaleRefusal> {
    if balance.state != SaleState::Open {
        return Err(SaleRefusal::SaleNotOpen);
    }
    if intent.payable != balance.payable {
        return Err(SaleRefusal::TotalMismatch);
    }
    let remaining = balance.payable.checked_sub(balance.applied)?;
    let amount = intent.amount.unwrap_or(remaining);
    if amount.amount_minor() <= 0 {
        return Err(SaleRefusal::TenderAmountInvalid);
    }
    let whole = amount == remaining;
    if !split_enabled && !(whole && matches!(intent.kind, TenderKind::Cash { .. })) {
        return Err(SaleRefusal::RecordedTendersDisabled);
    }
    if amount.amount_minor() > remaining.amount_minor() {
        return Err(SaleRefusal::AmountExceedsRemaining);
    }
    if balance.tenders >= MAX_TENDERS {
        return Err(SaleRefusal::TooManyTenders);
    }
    let zero = Money::new(0, balance.payable.currency());
    let (received, change) = match intent.kind {
        TenderKind::Cash { received, change } => {
            let cash = settle_cash(amount, received)?;
            if change != cash.change {
                return Err(SaleRefusal::ChangeMismatch);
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

/// Sale states (04 §8.4 `pos_sales.state`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SaleState {
    Open,
    Completed,
    Voided,
}

impl SaleState {
    /// The state as `pos_sales.state` stores it.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Completed => "completed",
            Self::Voided => "voided",
        }
    }
}

/// Voids an open sale (V20, CR-V20; V25). A completed sale is never voided,
/// and a sale holding a recorded tender isn't either: Scanpay can't hand that
/// payment back, so it is completed or returned, never abandoned. One holding
/// only cash can be abandoned (its cash goes back). The reason is free text
/// until a code list is needed; it must not be blank.
pub fn void(
    state: SaleState,
    has_recorded_tender: bool,
    reason: &str,
) -> Result<SaleState, SaleRefusal> {
    match state {
        SaleState::Completed => Err(SaleRefusal::SaleHasTender),
        SaleState::Voided => Err(SaleRefusal::SaleNotOpen),
        SaleState::Open if has_recorded_tender => Err(SaleRefusal::SaleHasRecordedTender),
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

    /// The Phase 1 call: one cash tender for the whole amount, the split
    /// setting off.
    fn tender_cash(
        state: SaleState,
        payable: Money,
        client: ClientFigures,
    ) -> Result<Settlement, SaleRefusal> {
        settle_tender(
            Balance {
                state,
                payable,
                applied: k(0),
                tenders: 0,
            },
            TenderIntent {
                payable: client.payable,
                amount: None,
                kind: TenderKind::Cash {
                    received: client.cash_received,
                    change: client.change,
                },
            },
            false,
        )
    }

    fn open(payable: i64, applied: i64, tenders: i64) -> Balance {
        Balance {
            state: SaleState::Open,
            payable: k(payable),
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
                method: RecordedMethod::MobileMoney,
                reference: Some("MM123".into()),
            },
        }
    }

    #[test]
    fn v25_a_partial_cash_tender_leaves_the_sale_open() {
        let s = settle_tender(
            open(10_000, 0, 0),
            cash(10_000, Some(4_000), 5_000, 1_000),
            true,
        )
        .unwrap();
        assert_eq!(
            (s.applied, s.received, s.change),
            (k(4_000), k(5_000), k(1_000))
        );
        assert!(!s.completes);
    }

    #[test]
    fn v25_the_tender_that_covers_the_rest_completes_the_sale() {
        let s = settle_tender(
            open(10_000, 4_000, 1),
            cash(10_000, None, 7_000, 1_000),
            true,
        )
        .unwrap();
        assert_eq!((s.applied, s.change), (k(6_000), k(1_000)));
        assert!(s.completes);
    }

    #[test]
    fn v25_change_is_worked_out_on_the_cash_part_only() {
        // K100 sale: K40 recorded, then the K60 left paid with K100 cash.
        let first = settle_tender(open(10_000, 0, 0), recorded(10_000, Some(4_000)), true).unwrap();
        assert_eq!(
            (first.applied, first.received, first.change),
            (k(4_000), k(0), k(0))
        );
        let last = settle_tender(
            open(10_000, 4_000, 1),
            cash(10_000, None, 10_000, 4_000),
            true,
        )
        .unwrap();
        assert_eq!((last.applied, last.change), (k(6_000), k(4_000)));
    }

    #[test]
    fn v25_a_recorded_tender_never_has_cash_figures() {
        let s = settle_tender(open(10_000, 0, 0), recorded(10_000, None), true).unwrap();
        assert_eq!((s.applied, s.received, s.change), (k(10_000), k(0), k(0)));
        assert!(s.completes);
    }

    #[test]
    fn v25_a_tender_over_what_is_left_is_refused_not_turned_into_change() {
        for intent in [
            recorded(10_000, Some(6_001)),
            cash(10_000, Some(6_001), 7_000, 999),
        ] {
            assert_eq!(
                settle_tender(open(10_000, 4_000, 1), intent, true),
                Err(SaleRefusal::AmountExceedsRemaining)
            );
        }
    }

    #[test]
    fn v25_a_tender_amount_is_positive() {
        for amount in [0, -1] {
            assert_eq!(
                settle_tender(open(10_000, 0, 0), recorded(10_000, Some(amount)), true),
                Err(SaleRefusal::TenderAmountInvalid)
            );
        }
    }

    #[test]
    fn v25_a_sale_takes_at_most_ten_tenders() {
        assert!(settle_tender(open(10_000, 900, 9), recorded(10_000, Some(100)), true).is_ok());
        assert_eq!(
            settle_tender(open(10_000, 1_000, 10), recorded(10_000, Some(100)), true),
            Err(SaleRefusal::TooManyTenders)
        );
    }

    #[test]
    fn v25_cash_still_needs_enough_cash_and_the_right_change() {
        assert_eq!(
            settle_tender(
                open(10_000, 0, 0),
                cash(10_000, Some(4_000), 3_999, 0),
                true
            ),
            Err(SaleRefusal::Underpaid)
        );
        assert_eq!(
            settle_tender(
                open(10_000, 0, 0),
                cash(10_000, Some(4_000), 5_000, 0),
                true
            ),
            Err(SaleRefusal::ChangeMismatch)
        );
    }

    #[test]
    fn v25_the_client_total_is_still_compared_on_every_tender() {
        assert_eq!(
            settle_tender(open(10_000, 4_000, 1), recorded(9_999, None), true),
            Err(SaleRefusal::TotalMismatch)
        );
    }

    #[test]
    fn v25_with_the_setting_off_only_the_whole_cash_tender_is_accepted() {
        for intent in [recorded(10_000, None), cash(10_000, Some(4_000), 4_000, 0)] {
            assert_eq!(
                settle_tender(open(10_000, 0, 0), intent, false),
                Err(SaleRefusal::RecordedTendersDisabled)
            );
        }
        // An amount spelled out that equals the whole sale is the same call.
        assert!(
            settle_tender(
                open(10_000, 0, 0),
                cash(10_000, Some(10_000), 10_000, 0),
                false
            )
            .is_ok()
        );
    }

    #[test]
    fn v25_a_tender_on_a_sale_that_is_not_open_is_refused_first() {
        for state in [SaleState::Completed, SaleState::Voided] {
            let balance = Balance {
                state,
                ..open(10_000, 0, 0)
            };
            assert_eq!(
                settle_tender(balance, recorded(1, Some(0)), true),
                Err(SaleRefusal::SaleNotOpen)
            );
        }
    }

    #[test]
    fn v25_a_method_is_one_of_four_and_a_reference_is_short_plain_text() {
        for (text, method) in [
            ("mobile_money", RecordedMethod::MobileMoney),
            ("card", RecordedMethod::Card),
            ("bank_transfer", RecordedMethod::BankTransfer),
            ("other", RecordedMethod::Other),
        ] {
            assert_eq!(RecordedMethod::parse(text), Ok(method));
            assert_eq!(method.as_str(), text);
        }
        assert_eq!(
            RecordedMethod::parse("cash"),
            Err(SaleRefusal::MethodInvalid)
        );
        assert_eq!(RecordedMethod::parse(""), Err(SaleRefusal::MethodInvalid));
        assert_eq!(tender_reference("  MM-123 "), Ok("MM-123".to_string()));
        for bad in ["", "   ", "a\nb", "x\u{7f}", &"r".repeat(65)] {
            assert_eq!(
                tender_reference(bad),
                Err(SaleRefusal::ReferenceInvalid),
                "{bad:?}"
            );
        }
        assert!(tender_reference(&"r".repeat(64)).is_ok());
    }

    #[test]
    fn v25_a_sale_with_a_recorded_tender_cannot_be_voided_but_cash_only_can() {
        assert_eq!(
            void(SaleState::Open, true, "customer left"),
            Err(SaleRefusal::SaleHasRecordedTender)
        );
        assert_eq!(
            void(SaleState::Open, false, "customer left"),
            Ok(SaleState::Voided)
        );
    }

    #[test]
    fn sale_states_have_their_stored_names() {
        assert_eq!(SaleState::Open.as_str(), "open");
        assert_eq!(SaleState::Completed.as_str(), "completed");
        assert_eq!(SaleState::Voided.as_str(), "voided");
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
        assert_eq!(sale.applied, k(8_500));
        assert_eq!(sale.change, k(1_500));
        assert!(sale.completes);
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
            (SaleRefusal::TooManyLines, "too_many_lines"),
            (SaleRefusal::SaleIdInvalid, "sale_id_invalid"),
            (SaleRefusal::ReasonTooLong, "reason_too_long"),
            (SaleRefusal::ReasonInvalid, "reason_invalid"),
            (
                SaleRefusal::AmountExceedsRemaining,
                "amount_exceeds_remaining",
            ),
            (SaleRefusal::TenderAmountInvalid, "tender_amount_invalid"),
            (SaleRefusal::TooManyTenders, "too_many_tenders"),
            (SaleRefusal::MethodInvalid, "method_invalid"),
            (SaleRefusal::ReferenceInvalid, "reference_invalid"),
            (SaleRefusal::RecordedTendersDisabled, "tender_kind_disabled"),
            (
                SaleRefusal::SaleHasRecordedTender,
                "sale_has_recorded_tender",
            ),
        ];
        for (refusal, code) in expected {
            assert_eq!(refusal.code(), code);
        }
    }
    /// A UUID v7 for `ms` since the Unix epoch.
    fn v7(ms: i64) -> Uuid {
        let bits = (u128::from(ms as u64) << 80) | (0x7u128 << 76) | (0x2u128 << 62) | 1;
        Uuid::from_u128(bits)
    }

    const NOW: i64 = 1_797_000_000_000;

    #[test]
    fn a_sale_id_made_just_now_is_accepted() {
        for ms in [NOW, NOW - SALE_ID_MAX_AGE_MS, NOW + SALE_ID_MAX_AHEAD_MS] {
            assert_eq!(check_sale_id(v7(ms), NOW), Ok(()), "{ms}");
        }
    }

    #[test]
    fn a_sale_id_too_old_or_too_far_ahead_is_refused() {
        for ms in [
            NOW - SALE_ID_MAX_AGE_MS - 1,
            NOW + SALE_ID_MAX_AHEAD_MS + 1,
            0,
        ] {
            assert_eq!(
                check_sale_id(v7(ms), NOW),
                Err(SaleRefusal::SaleIdInvalid),
                "{ms}"
            );
        }
    }

    #[test]
    fn a_sale_id_that_is_not_v7_is_refused() {
        let v4 = Uuid::from_u128(v7(NOW).as_u128() & !(0xFu128 << 76) | (0x4u128 << 76));
        assert_eq!(check_sale_id(v4, NOW), Err(SaleRefusal::SaleIdInvalid));
        assert_eq!(
            check_sale_id(Uuid::nil(), NOW),
            Err(SaleRefusal::SaleIdInvalid)
        );
    }

    #[test]
    fn a_sale_has_one_to_two_hundred_lines() {
        assert_eq!(check_lines(&[]), Err(SaleRefusal::EmptySale));
        assert_eq!(check_lines(&[1; MAX_LINES]), Ok(()));
        assert_eq!(
            check_lines(&[1; MAX_LINES + 1]),
            Err(SaleRefusal::TooManyLines)
        );
    }

    #[test]
    fn a_quantity_is_one_to_9999() {
        assert_eq!(check_lines(&[1, MAX_QUANTITY]), Ok(()));
        for bad in [0, MAX_QUANTITY + 1] {
            assert_eq!(
                check_lines(&[1, bad]),
                Err(SaleRefusal::QuantityInvalid),
                "{bad}"
            );
        }
    }

    #[test]
    fn a_payable_amount_is_at_most_ten_million_kwacha() {
        assert_eq!(payable(&[line(1, PAYABLE_MAX)]), Ok(k(PAYABLE_MAX)));
        assert_eq!(
            payable(&[line(1, PAYABLE_MAX), line(1, 1)]),
            Err(SaleRefusal::AmountOutOfRange)
        );
    }

    #[test]
    fn a_void_reason_is_trimmed_and_checked() {
        assert_eq!(
            void_reason("  customer left "),
            Ok("customer left".to_owned())
        );
        assert_eq!(
            void_reason(&"x".repeat(REASON_MAX)),
            Ok("x".repeat(REASON_MAX))
        );
        assert_eq!(void_reason(" \t "), Err(SaleRefusal::ReasonRequired));
        assert_eq!(
            void_reason(&"x".repeat(REASON_MAX + 1)),
            Err(SaleRefusal::ReasonTooLong)
        );
        assert_eq!(void_reason("bad\nline"), Err(SaleRefusal::ReasonInvalid));
    }

    #[test]
    fn v28_a_receipt_number_is_branch_till_and_six_digit_sequence() {
        assert_eq!(receipt_number("T03", 123), "B01-T03-000123");
        assert_eq!(receipt_number("FRONT1", 1_234_567), "B01-FRONT1-1234567");
    }
}
