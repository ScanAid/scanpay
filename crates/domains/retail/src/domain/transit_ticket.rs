//! Transit ticket sales (04 §8.4; V2, decided by Mwapsam 27 Dec 2026). A
//! cashier creates an open ticket sale for one scheduled trip with 1 to 20
//! tickets, each a forward stop pair priced by the server from the fare in
//! force; the sale holds those seats. The till session's opener tenders it by
//! a sale's rules; the tender that covers it pays it, issues its receipt
//! number and makes its tickets valid. Before any tender it can be voided
//! with a reason, freeing the seats. A valid ticket is validated once at
//! boarding, while its trip is scheduled; once the trip departs, an
//! unvalidated ticket is expired.
//!
//! Only the pure money helpers of a sale are reused (cash change, the
//! receipt number's shape); the ticket sale's own states and refusals are its
//! own, as each industry module owns its lifecycle (04 §8.4).

use scanpay_types::{Money, ValidationError};

use super::sale::{self, MAX_TENDERS, SaleRefusal, Settlement, TenderIntent, TenderKind};
use super::transit::TicketRequest;

/// At most this many tickets in one sale.
pub const TICKETS_MAX: usize = 20;

/// Why a ticket command is refused. The codes are part of the API contract;
/// never change one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum TicketRefusal {
    #[error("a ticket sale id is the device's UUID v7, made now")]
    SaleIdInvalid,
    #[error("a ticket sale has 1 to 20 tickets")]
    TicketCountInvalid,
    #[error("the ticket sale is not open")]
    SaleNotOpen,
    #[error("a ticket sale with a tender can't be voided")]
    SaleHasTender,
    #[error("only the cashier who created the sale, a Manager or an Owner may void it")]
    VoidNotAllowed,
    #[error("the client's total differs from the server's")]
    TotalMismatch,
    #[error("a tender amount must be more than zero")]
    TenderAmountInvalid,
    #[error("recorded and split tenders are not enabled")]
    RecordedTendersDisabled,
    #[error("a tender can't be more than what is left to pay")]
    AmountExceedsRemaining,
    #[error("a ticket sale takes at most 10 tenders")]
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
    #[error("the ticket was already validated")]
    AlreadyValidated,
    #[error("the ticket is not paid for")]
    TicketNotValid,
    #[error("the ticket's trip has departed")]
    TicketExpired,
    #[error("a refund of the ticket is open")]
    RefundPending,
    #[error("the refund would exceed the cash the sale kept")]
    ExceedsCashPaid,
    #[error("each ticket on a trip with numbered seats takes a seat")]
    SeatRequired,
    #[error("this trip's seats aren't numbered")]
    SeatNotNumbered,
    #[error("the trip has fewer seats than that")]
    SeatOutOfRange,
    #[error("a seat is taken once in a sale")]
    SeatRepeated,
    #[error("another ticket holds that seat")]
    SeatTaken,
    #[error("a stored status is not one this build knows")]
    StatusInvalid,
}

impl TicketRefusal {
    /// The API refusal code, stable for clients. A stored status this build
    /// doesn't know is a server fault, never the caller's.
    pub fn code(self) -> &'static str {
        match self {
            Self::SaleIdInvalid => "ticket_sale_id_invalid",
            Self::TicketCountInvalid => "ticket_count_invalid",
            Self::SaleNotOpen => "ticket_sale_not_open",
            Self::SaleHasTender => "ticket_sale_has_tender",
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
            Self::AlreadyValidated => "ticket_already_validated",
            Self::TicketNotValid => "ticket_not_valid",
            Self::TicketExpired => "ticket_expired",
            Self::RefundPending => "ticket_refund_pending",
            Self::ExceedsCashPaid => "exceeds_cash_paid",
            Self::SeatRequired => "seat_required",
            Self::SeatNotNumbered => "seat_not_numbered",
            Self::SeatOutOfRange => "seat_out_of_range",
            Self::SeatRepeated => "seat_repeated",
            Self::SeatTaken => "seat_taken",
            Self::StatusInvalid => "internal_error",
        }
    }
}

impl From<ValidationError> for TicketRefusal {
    fn from(e: ValidationError) -> Self {
        match e {
            ValidationError::CurrencyMismatch => Self::CurrencyMismatch,
            _ => Self::AmountOutOfRange,
        }
    }
}

/// The money helpers borrowed from a sale answer in a sale's codes; these
/// are the ones they can give.
impl From<SaleRefusal> for TicketRefusal {
    fn from(e: SaleRefusal) -> Self {
        match e {
            SaleRefusal::Underpaid => Self::Underpaid,
            SaleRefusal::CurrencyMismatch => Self::CurrencyMismatch,
            SaleRefusal::ReasonRequired => Self::ReasonRequired,
            SaleRefusal::ReasonTooLong => Self::ReasonTooLong,
            SaleRefusal::ReasonInvalid => Self::ReasonInvalid,
            _ => Self::AmountOutOfRange,
        }
    }
}

/// A ticket sale's status: open until the tender that covers it makes it
/// paid, or voided before any tender. Paid and voided are final.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TicketSaleStatus {
    Open,
    Paid,
    Voided,
}

impl TicketSaleStatus {
    pub fn parse(raw: &str) -> Result<Self, TicketRefusal> {
        match raw {
            "open" => Ok(Self::Open),
            "paid" => Ok(Self::Paid),
            "voided" => Ok(Self::Voided),
            _ => Err(TicketRefusal::StatusInvalid),
        }
    }
}

/// A ticket's status: `pending` while its sale is open, `valid` once paid,
/// `validated` at boarding, `voided` with its sale, `cancelled` when an
/// approved refund of it is paid out. Expired is not stored: it is a valid
/// ticket whose trip has departed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TicketStatus {
    Pending,
    Valid,
    Validated,
    Voided,
    Cancelled,
}

impl TicketStatus {
    pub fn parse(raw: &str) -> Result<Self, TicketRefusal> {
        match raw {
            "pending" => Ok(Self::Pending),
            "valid" => Ok(Self::Valid),
            "validated" => Ok(Self::Validated),
            "voided" => Ok(Self::Voided),
            "cancelled" => Ok(Self::Cancelled),
            _ => Err(TicketRefusal::StatusInvalid),
        }
    }
}

/// The ticket sale id is the device's, as a sale id is: a v7 id whose time
/// is within the same window of `now_ms`.
pub fn check_ticket_sale_id(id: uuid::Uuid, now_ms: i64) -> Result<(), TicketRefusal> {
    sale::check_sale_id(id, now_ms).map_err(|_| TicketRefusal::SaleIdInvalid)
}

/// A sale holds 1 to 20 tickets.
pub fn check_ticket_count(count: usize) -> Result<(), TicketRefusal> {
    if (1..=TICKETS_MAX).contains(&count) {
        Ok(())
    } else {
        Err(TicketRefusal::TicketCountInvalid)
    }
}

/// What the server knows of a ticket sale, read under its lock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TicketSaleBalance {
    pub status: TicketSaleStatus,
    pub total: Money,
    pub applied: Money,
    pub tenders: i64,
}

/// Settles one tender against an open ticket sale, by a sale's rules (V25):
/// cash over the amount is change, an amount over what is left is refused,
/// and with `split_enabled` off only one cash tender for the whole sale is
/// accepted.
pub fn settle_ticket_tender(
    balance: TicketSaleBalance,
    intent: TenderIntent,
    split_enabled: bool,
) -> Result<Settlement, TicketRefusal> {
    if balance.status != TicketSaleStatus::Open {
        return Err(TicketRefusal::SaleNotOpen);
    }
    if intent.payable != balance.total {
        return Err(TicketRefusal::TotalMismatch);
    }
    let remaining = balance.total.checked_sub(balance.applied)?;
    let amount = intent.amount.unwrap_or(remaining);
    if amount.amount_minor() <= 0 {
        return Err(TicketRefusal::TenderAmountInvalid);
    }
    let whole = amount == remaining;
    if !split_enabled && !(whole && matches!(intent.kind, TenderKind::Cash { .. })) {
        return Err(TicketRefusal::RecordedTendersDisabled);
    }
    if amount.amount_minor() > remaining.amount_minor() {
        return Err(TicketRefusal::AmountExceedsRemaining);
    }
    if balance.tenders >= MAX_TENDERS {
        return Err(TicketRefusal::TooManyTenders);
    }
    let zero = Money::new(0, balance.total.currency());
    let (received, change) = match intent.kind {
        TenderKind::Cash { received, change } => {
            let cash = sale::settle_cash(amount, received)?;
            if change != cash.change {
                return Err(TicketRefusal::ChangeMismatch);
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

/// A void reason, trimmed: not blank, at most 200 characters, no control
/// characters.
pub fn void_reason(raw: &str) -> Result<String, TicketRefusal> {
    Ok(sale::void_reason(raw)?)
}

/// Only an open ticket sale with no tender is voided, by the cashier who
/// created it or by someone holding `till.manage` at its till.
pub fn check_may_void(
    status: TicketSaleStatus,
    tenders: i64,
    actor_is_creator: bool,
    actor_may_manage: bool,
) -> Result<(), TicketRefusal> {
    if status != TicketSaleStatus::Open {
        return Err(TicketRefusal::SaleNotOpen);
    }
    if tenders > 0 {
        return Err(TicketRefusal::SaleHasTender);
    }
    if !(actor_is_creator || actor_may_manage) {
        return Err(TicketRefusal::VoidNotAllowed);
    }
    Ok(())
}

/// A ticket is validated once, only when paid for and while its trip has not
/// departed.
pub fn check_may_validate(status: TicketStatus, trip_departed: bool) -> Result<(), TicketRefusal> {
    match status {
        TicketStatus::Validated => Err(TicketRefusal::AlreadyValidated),
        TicketStatus::Pending | TicketStatus::Voided | TicketStatus::Cancelled => {
            Err(TicketRefusal::TicketNotValid)
        }
        TicketStatus::Valid if trip_departed => Err(TicketRefusal::TicketExpired),
        TicketStatus::Valid => Ok(()),
    }
}

/// A ticket can be cancelled for a refund only while it is valid and its
/// trip hasn't departed, by the rules of validation: a validated ticket has
/// been used.
pub fn check_may_refund(status: TicketStatus, trip_departed: bool) -> Result<(), TicketRefusal> {
    check_may_validate(status, trip_departed)
}

/// What a ticket's refund pays back: its fare, but never past the cash its
/// sale kept (`kept`: its cash tenders applied) less the refunds of the
/// sale's other tickets that weren't rejected (`taken`). The recorded part
/// of a sale is refunded outside Scanpay (V25); a ticket with no cash left to
/// give back is refused `exceeds_cash_paid`.
/// The seats a sale's tickets ask for, against their trip: on a trip whose
/// seats are numbered, one of its `trip_seats` for every ticket, each once;
/// on any other trip, none. Whether a seat is free is the command's check
/// (`seat_taken`).
pub fn check_seats(
    numbered: bool,
    trip_seats: i16,
    tickets: &[TicketRequest],
) -> Result<(), TicketRefusal> {
    if !numbered {
        return match tickets.iter().any(|t| t.seat().is_some()) {
            true => Err(TicketRefusal::SeatNotNumbered),
            false => Ok(()),
        };
    }
    let mut seats = Vec::with_capacity(tickets.len());
    for ticket in tickets {
        let Some(seat) = ticket.seat() else {
            return Err(TicketRefusal::SeatRequired);
        };
        if seat.number() > trip_seats {
            return Err(TicketRefusal::SeatOutOfRange);
        }
        seats.push(seat);
    }
    seats.sort_unstable();
    if seats.windows(2).any(|pair| pair[0] == pair[1]) {
        return Err(TicketRefusal::SeatRepeated);
    }
    Ok(())
}

pub fn ticket_refund_amount(fare: i64, kept: i64, taken: i64) -> Result<i64, TicketRefusal> {
    let left = kept.saturating_sub(taken);
    if left <= 0 {
        return Err(TicketRefusal::ExceedsCashPaid);
    }
    Ok(fare.min(left))
}

#[cfg(test)]
mod tests {
    use scanpay_types::Currency;

    use super::super::transit::{Leg, SeatNo};
    use super::*;

    fn wanted(seats: &[Option<i64>]) -> Vec<TicketRequest> {
        seats
            .iter()
            .map(|s| {
                TicketRequest::new(
                    Leg::parse(1, 2).unwrap(),
                    s.map(|n| SeatNo::parse(n).unwrap()),
                )
            })
            .collect()
    }

    #[test]
    fn a_numbered_trip_takes_one_of_its_seats_for_each_ticket_once() {
        assert_eq!(check_seats(true, 10, &wanted(&[Some(1), Some(10)])), Ok(()));
        assert_eq!(
            check_seats(true, 10, &wanted(&[Some(1), None])),
            Err(TicketRefusal::SeatRequired)
        );
        assert_eq!(
            check_seats(true, 10, &wanted(&[Some(11)])),
            Err(TicketRefusal::SeatOutOfRange)
        );
        assert_eq!(
            check_seats(true, 10, &wanted(&[Some(4), Some(4)])),
            Err(TicketRefusal::SeatRepeated)
        );
    }

    #[test]
    fn an_unnumbered_trip_takes_no_seat() {
        assert_eq!(check_seats(false, 10, &wanted(&[None, None])), Ok(()));
        assert_eq!(
            check_seats(false, 10, &wanted(&[None, Some(1)])),
            Err(TicketRefusal::SeatNotNumbered)
        );
    }

    fn zmw(minor: i64) -> Money {
        Money::new(minor, Currency::Zmw)
    }

    fn balance(total: i64, applied: i64, tenders: i64) -> TicketSaleBalance {
        TicketSaleBalance {
            status: TicketSaleStatus::Open,
            total: zmw(total),
            applied: zmw(applied),
            tenders,
        }
    }

    fn cash(payable: i64, received: i64, change: i64) -> TenderIntent {
        TenderIntent {
            payable: zmw(payable),
            amount: None,
            kind: TenderKind::Cash {
                received: zmw(received),
                change: zmw(change),
            },
        }
    }

    #[test]
    fn a_sale_holds_one_to_twenty_tickets() {
        assert_eq!(
            check_ticket_count(0),
            Err(TicketRefusal::TicketCountInvalid)
        );
        assert!(check_ticket_count(1).is_ok());
        assert!(check_ticket_count(20).is_ok());
        assert_eq!(
            check_ticket_count(21),
            Err(TicketRefusal::TicketCountInvalid)
        );
    }

    #[test]
    fn a_whole_cash_tender_completes_the_sale_with_change() {
        let settled =
            settle_ticket_tender(balance(15_000, 0, 0), cash(15_000, 20_000, 5_000), false)
                .expect("settles");
        assert!(settled.completes);
        assert_eq!(settled.applied, zmw(15_000));
        assert_eq!(settled.change, zmw(5_000));
    }

    #[test]
    fn the_clients_figures_are_compared_never_trusted() {
        assert_eq!(
            settle_ticket_tender(balance(15_000, 0, 0), cash(14_000, 15_000, 1_000), false),
            Err(TicketRefusal::TotalMismatch)
        );
        assert_eq!(
            settle_ticket_tender(balance(15_000, 0, 0), cash(15_000, 20_000, 4_000), false),
            Err(TicketRefusal::ChangeMismatch)
        );
        assert_eq!(
            settle_ticket_tender(balance(15_000, 0, 0), cash(15_000, 10_000, 0), false),
            Err(TicketRefusal::Underpaid)
        );
    }

    #[test]
    fn with_split_tenders_off_only_one_whole_cash_tender_is_accepted() {
        let mut part = cash(15_000, 5_000, 0);
        part.amount = Some(zmw(5_000));
        assert_eq!(
            settle_ticket_tender(balance(15_000, 0, 0), part.clone(), false),
            Err(TicketRefusal::RecordedTendersDisabled)
        );
        let settled = settle_ticket_tender(balance(15_000, 0, 0), part, true).expect("part");
        assert!(!settled.completes);
    }

    #[test]
    fn a_closed_sale_or_a_full_one_takes_no_tender() {
        let mut paid = balance(15_000, 15_000, 1);
        paid.status = TicketSaleStatus::Paid;
        assert_eq!(
            settle_ticket_tender(paid, cash(15_000, 15_000, 0), true),
            Err(TicketRefusal::SaleNotOpen)
        );
        let mut over = cash(15_000, 20_000, 0);
        over.amount = Some(zmw(20_000));
        assert_eq!(
            settle_ticket_tender(balance(15_000, 0, 0), over, true),
            Err(TicketRefusal::AmountExceedsRemaining)
        );
        assert_eq!(
            settle_ticket_tender(balance(15_000, 100, 10), cash(15_000, 14_900, 0), true),
            Err(TicketRefusal::TooManyTenders)
        );
    }

    #[test]
    fn only_an_open_untendered_sale_is_voided_by_its_creator_or_a_manager() {
        assert!(check_may_void(TicketSaleStatus::Open, 0, true, false).is_ok());
        assert!(check_may_void(TicketSaleStatus::Open, 0, false, true).is_ok());
        assert_eq!(
            check_may_void(TicketSaleStatus::Open, 0, false, false),
            Err(TicketRefusal::VoidNotAllowed)
        );
        assert_eq!(
            check_may_void(TicketSaleStatus::Open, 1, true, false),
            Err(TicketRefusal::SaleHasTender)
        );
        assert_eq!(
            check_may_void(TicketSaleStatus::Paid, 0, true, false),
            Err(TicketRefusal::SaleNotOpen)
        );
    }

    #[test]
    fn a_ticket_is_validated_once_while_its_trip_has_not_departed() {
        assert!(check_may_validate(TicketStatus::Valid, false).is_ok());
        assert_eq!(
            check_may_validate(TicketStatus::Valid, true),
            Err(TicketRefusal::TicketExpired)
        );
        assert_eq!(
            check_may_validate(TicketStatus::Validated, false),
            Err(TicketRefusal::AlreadyValidated)
        );
        assert_eq!(
            check_may_validate(TicketStatus::Pending, false),
            Err(TicketRefusal::TicketNotValid)
        );
        assert_eq!(
            check_may_validate(TicketStatus::Voided, false),
            Err(TicketRefusal::TicketNotValid)
        );
    }

    #[test]
    fn statuses_round_trip_and_unknown_ones_are_a_server_fault() {
        assert_eq!(TicketStatus::parse("valid"), Ok(TicketStatus::Valid));
        assert_eq!(
            TicketSaleStatus::parse("voided"),
            Ok(TicketSaleStatus::Voided)
        );
        assert_eq!(
            TicketStatus::parse("expired").map_err(|e| e.code()),
            Err("internal_error")
        );
    }

    #[test]
    fn a_cancelled_ticket_is_stored_and_never_validated() {
        assert_eq!(
            TicketStatus::parse("cancelled"),
            Ok(TicketStatus::Cancelled)
        );
        assert_eq!(
            check_may_validate(TicketStatus::Cancelled, false),
            Err(TicketRefusal::TicketNotValid)
        );
    }

    #[test]
    fn v2_only_a_valid_ticket_before_departure_is_refunded() {
        assert_eq!(check_may_refund(TicketStatus::Valid, false), Ok(()));
        assert_eq!(
            check_may_refund(TicketStatus::Valid, true),
            Err(TicketRefusal::TicketExpired)
        );
        assert_eq!(
            check_may_refund(TicketStatus::Validated, false),
            Err(TicketRefusal::AlreadyValidated)
        );
        for status in [
            TicketStatus::Pending,
            TicketStatus::Voided,
            TicketStatus::Cancelled,
        ] {
            assert_eq!(
                check_may_refund(status, false),
                Err(TicketRefusal::TicketNotValid)
            );
        }
    }

    #[test]
    fn v2_a_refund_is_the_fare_within_the_cash_the_sale_kept() {
        // Paid all in cash: the whole fare.
        assert_eq!(ticket_refund_amount(15_000, 30_000, 0), Ok(15_000));
        // Part recorded: only the cash left.
        assert_eq!(ticket_refund_amount(15_000, 10_000, 0), Ok(10_000));
        assert_eq!(ticket_refund_amount(15_000, 30_000, 20_000), Ok(10_000));
        // No cash left to give back.
        assert_eq!(
            ticket_refund_amount(15_000, 10_000, 10_000).map_err(|e| e.code()),
            Err("exceeds_cash_paid")
        );
        assert_eq!(
            ticket_refund_amount(15_000, 0, 0),
            Err(TicketRefusal::ExceedsCashPaid)
        );
    }
}
