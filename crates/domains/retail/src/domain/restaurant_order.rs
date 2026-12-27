//! Restaurant open orders (04 §8.4; V5, decided by Mwapsam 26 Dec 2026). An
//! order is the work: it is opened at a till in an open session, takes lines
//! that are added, changed or removed as records, and ends cancelled with a
//! reason, or is billed (a bill is the money: see `restaurant_bill`). One order at
//! a time per table. The limits are a sale's: 200 lines, a quantity of 1 to
//! 9,999, and an order id that is a v7 id made within the online window.

use uuid::Uuid;

use super::sale::{self, MAX_LINES, MAX_QUANTITY, REASON_MAX};

/// Why an order command is refused. The codes are part of the API contract;
/// never change one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum OrderRefusal {
    #[error("the order id must be a UUID v7 made within the last few minutes")]
    OrderIdInvalid,
    #[error("a quantity is 1 to 9,999")]
    QuantityInvalid,
    #[error("an order has at most 200 lines")]
    TooManyLines,
    #[error("the order is not open")]
    NotOpen,
    #[error("a cancel needs a reason")]
    ReasonRequired,
    #[error("a cancel reason is at most 200 characters")]
    ReasonTooLong,
    #[error("a cancel reason can't contain control characters")]
    ReasonInvalid,
    #[error("only the cashier who opened the order, a Manager or an Owner may cancel it")]
    CancelNotAllowed,
    #[error("a stored order status is not one this build knows")]
    StatusInvalid,
}

impl OrderRefusal {
    /// The API refusal code, stable for clients. A stored status this build
    /// doesn't know is a server fault, never the caller's.
    pub fn code(self) -> &'static str {
        match self {
            Self::OrderIdInvalid => "order_id_invalid",
            Self::QuantityInvalid => "quantity_invalid",
            Self::TooManyLines => "too_many_lines",
            Self::NotOpen => "order_not_open",
            Self::ReasonRequired => "reason_required",
            Self::ReasonTooLong => "reason_too_long",
            Self::ReasonInvalid => "reason_invalid",
            Self::CancelNotAllowed => "cancel_not_allowed",
            Self::StatusInvalid => "internal_error",
        }
    }
}

/// An order's status: open while it takes lines; billed while its bill is
/// unpaid (a void reopens it); closed once its bill is paid; or cancelled.
/// Closed and cancelled are final.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OrderStatus {
    Open,
    Billed,
    Closed,
    Cancelled,
}

impl OrderStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Billed => "billed",
            Self::Closed => "closed",
            Self::Cancelled => "cancelled",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, OrderRefusal> {
        match raw {
            "open" => Ok(Self::Open),
            "billed" => Ok(Self::Billed),
            "closed" => Ok(Self::Closed),
            "cancelled" => Ok(Self::Cancelled),
            _ => Err(OrderRefusal::StatusInvalid),
        }
    }
}

/// Only an open order changes.
pub fn check_open(status: OrderStatus) -> Result<(), OrderRefusal> {
    match status {
        OrderStatus::Open => Ok(()),
        OrderStatus::Billed | OrderStatus::Closed | OrderStatus::Cancelled => {
            Err(OrderRefusal::NotOpen)
        }
    }
}

/// The order id is the device's, as a sale id is: a v7 id whose time is
/// within the same window of `now_ms`.
pub fn check_order_id(id: Uuid, now_ms: i64) -> Result<(), OrderRefusal> {
    sale::check_sale_id(id, now_ms).map_err(|_| OrderRefusal::OrderIdInvalid)
}

pub fn check_quantity(quantity: u32) -> Result<(), OrderRefusal> {
    if (1..=MAX_QUANTITY).contains(&quantity) {
        Ok(())
    } else {
        Err(OrderRefusal::QuantityInvalid)
    }
}

/// Whether another line fits, given how many lines the order has now.
pub fn check_room_for_a_line(lines_now: usize) -> Result<(), OrderRefusal> {
    if lines_now < MAX_LINES {
        Ok(())
    } else {
        Err(OrderRefusal::TooManyLines)
    }
}

/// A cancel reason, trimmed: not blank, at most 200 characters, no control
/// characters.
pub fn cancel_reason(raw: &str) -> Result<String, OrderRefusal> {
    let reason = raw.trim();
    if reason.is_empty() {
        return Err(OrderRefusal::ReasonRequired);
    }
    if reason.chars().count() > REASON_MAX {
        return Err(OrderRefusal::ReasonTooLong);
    }
    if reason.chars().any(char::is_control) {
        return Err(OrderRefusal::ReasonInvalid);
    }
    Ok(reason.to_owned())
}

/// The cashier who opened the order, a Manager or an Owner may cancel it.
pub fn may_cancel(actor_is_opener: bool, actor_may_manage: bool) -> bool {
    actor_is_opener || actor_may_manage
}

pub fn check_may_cancel(actor_is_opener: bool, actor_may_manage: bool) -> Result<(), OrderRefusal> {
    if may_cancel(actor_is_opener, actor_may_manage) {
        Ok(())
    } else {
        Err(OrderRefusal::CancelNotAllowed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    fn id_at(ms: i64) -> Uuid {
        let ms = u64::try_from(ms).unwrap();
        let bits = (u128::from(ms) << 80) | (0x7_u128 << 76) | (0x8_u128 << 62) | 1;
        Uuid::from_u128(bits)
    }

    const NOW: i64 = 1_800_000_000_000;

    #[test]
    fn an_order_is_open_or_cancelled_and_only_an_open_order_changes() {
        assert_eq!(OrderStatus::parse("open"), Ok(OrderStatus::Open));
        assert_eq!(OrderStatus::parse("cancelled"), Ok(OrderStatus::Cancelled));
        assert_eq!(OrderStatus::parse("Open"), Err(OrderRefusal::StatusInvalid));
        assert_eq!(OrderStatus::Open.as_str(), "open");
        assert_eq!(OrderStatus::Cancelled.as_str(), "cancelled");
        assert_eq!(check_open(OrderStatus::Open), Ok(()));
        assert_eq!(
            check_open(OrderStatus::Cancelled),
            Err(OrderRefusal::NotOpen)
        );
    }

    #[test]
    fn a_billed_order_waits_for_its_bill_and_a_paid_one_is_closed() {
        for (text, status) in [
            ("billed", OrderStatus::Billed),
            ("closed", OrderStatus::Closed),
        ] {
            assert_eq!(OrderStatus::parse(text), Ok(status));
            assert_eq!(status.as_str(), text);
            assert_eq!(check_open(status), Err(OrderRefusal::NotOpen));
        }
    }

    #[test]
    fn an_order_id_is_a_v7_id_made_within_the_online_window_like_a_sale_id() {
        assert_eq!(check_order_id(id_at(NOW), NOW), Ok(()));
        assert_eq!(check_order_id(id_at(NOW - 9 * 60 * 1000), NOW), Ok(()));
        assert_eq!(check_order_id(id_at(NOW + 90 * 1000), NOW), Ok(()));
        for bad in [
            id_at(NOW - 11 * 60 * 1000),
            id_at(NOW + 3 * 60 * 1000),
            Uuid::from_u128(0x0193_b3a0_0000_4000_8000_0000_0000_0001),
            Uuid::nil(),
        ] {
            assert_eq!(
                check_order_id(bad, NOW),
                Err(OrderRefusal::OrderIdInvalid),
                "{bad}"
            );
        }
    }

    #[test]
    fn a_quantity_is_one_to_9999() {
        assert_eq!(check_quantity(1), Ok(()));
        assert_eq!(check_quantity(9_999), Ok(()));
        for bad in [0, 10_000, u32::MAX] {
            assert_eq!(check_quantity(bad), Err(OrderRefusal::QuantityInvalid));
        }
    }

    #[test]
    fn an_order_has_at_most_200_lines_so_the_201st_is_refused() {
        assert_eq!(check_room_for_a_line(0), Ok(()));
        assert_eq!(check_room_for_a_line(199), Ok(()));
        assert_eq!(check_room_for_a_line(200), Err(OrderRefusal::TooManyLines));
    }

    #[test]
    fn a_cancel_reason_is_trimmed_one_to_200_characters_of_plain_text() {
        assert_eq!(cancel_reason("  customer left ").unwrap(), "customer left");
        assert_eq!(cancel_reason("   "), Err(OrderRefusal::ReasonRequired));
        assert_eq!(cancel_reason(""), Err(OrderRefusal::ReasonRequired));
        assert!(cancel_reason(&"é".repeat(200)).is_ok());
        assert_eq!(
            cancel_reason(&"a".repeat(201)),
            Err(OrderRefusal::ReasonTooLong)
        );
        assert_eq!(cancel_reason("no\nway"), Err(OrderRefusal::ReasonInvalid));
    }

    #[test]
    fn the_opener_a_manager_or_an_owner_may_cancel_and_nobody_else() {
        assert!(may_cancel(true, false));
        assert!(may_cancel(false, true));
        assert!(may_cancel(true, true));
        assert!(!may_cancel(false, false));
        assert_eq!(
            check_may_cancel(false, false),
            Err(OrderRefusal::CancelNotAllowed)
        );
        assert_eq!(check_may_cancel(true, false), Ok(()));
    }

    #[test]
    fn each_order_refusal_has_a_stable_api_code() {
        for (refusal, code) in [
            (OrderRefusal::OrderIdInvalid, "order_id_invalid"),
            (OrderRefusal::QuantityInvalid, "quantity_invalid"),
            (OrderRefusal::TooManyLines, "too_many_lines"),
            (OrderRefusal::NotOpen, "order_not_open"),
            (OrderRefusal::ReasonRequired, "reason_required"),
            (OrderRefusal::ReasonTooLong, "reason_too_long"),
            (OrderRefusal::ReasonInvalid, "reason_invalid"),
            (OrderRefusal::CancelNotAllowed, "cancel_not_allowed"),
            (OrderRefusal::StatusInvalid, "internal_error"),
        ] {
            assert_eq!(refusal.code(), code);
        }
    }
}
