//! Stock (POS-13; decided by Mwapsam 21 Dec 2026): what a member may record
//! by hand. Sales and returns move stock by themselves. The tables' checks
//! say the same (migration `20261221000004`). Whole units only (V3 is Open).

use crate::domain::{
    sale::{SaleRefusal, void_reason},
    tax::parse_instant,
};

/// The most units one movement or opening count holds (Proposed).
pub const MAX_UNITS: i64 = 1_000_000;

/// Why a stock request is refused (400, not stored). The codes are part of
/// the API contract; never change one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum StockRefusal {
    #[error("the quantity is out of range")]
    QuantityInvalid,
    #[error("an adjustment needs a reason")]
    ReasonRequired,
    #[error("a reason is at most 200 characters")]
    ReasonTooLong,
    #[error("a reason can't contain control characters")]
    ReasonInvalid,
    #[error("changed_since is an `as_of` this list returned")]
    ChangedSinceInvalid,
}

impl StockRefusal {
    /// Stable machine-readable code returned by the API.
    pub fn code(self) -> &'static str {
        match self {
            Self::QuantityInvalid => "quantity_invalid",
            Self::ReasonRequired => "reason_required",
            Self::ReasonTooLong => "reason_too_long",
            Self::ReasonInvalid => "reason_invalid",
            Self::ChangedSinceInvalid => "changed_since_invalid",
        }
    }
}

/// Checks an `as_of` handed back as `changed_since`.
pub fn changed_since(text: &str) -> Result<(), StockRefusal> {
    parse_instant(text)
        .map(|_| ())
        .map_err(|_| StockRefusal::ChangedSinceInvalid)
}

/// The movements a member records.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordedKind {
    Received,
    Adjustment,
}

impl RecordedKind {
    /// The stored name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Received => "received",
            Self::Adjustment => "adjustment",
        }
    }
}

/// A validated movement: goods received (1 or more, with an optional note),
/// or an adjustment up or down, always with its reason.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordedMovement {
    pub kind: RecordedKind,
    pub quantity: i64,
    pub reason: Option<String>,
}

impl RecordedMovement {
    pub fn parse(
        kind: RecordedKind,
        quantity: i64,
        reason: Option<&str>,
    ) -> Result<Self, StockRefusal> {
        let allowed = match kind {
            RecordedKind::Received => 1..=MAX_UNITS,
            RecordedKind::Adjustment => -MAX_UNITS..=MAX_UNITS,
        };
        if quantity == 0 || !allowed.contains(&quantity) {
            return Err(StockRefusal::QuantityInvalid);
        }
        let reason = reason.map(note).transpose()?;
        if kind == RecordedKind::Adjustment && reason.is_none() {
            return Err(StockRefusal::ReasonRequired);
        }
        Ok(Self {
            kind,
            quantity,
            reason,
        })
    }
}

/// How many are on the shelf when tracking starts: 0 or more.
pub fn opening_count(count: i64) -> Result<i64, StockRefusal> {
    if (0..=MAX_UNITS).contains(&count) {
        Ok(count)
    } else {
        Err(StockRefusal::QuantityInvalid)
    }
}

/// A reason, trimmed, by the same rules as a void reason.
fn note(raw: &str) -> Result<String, StockRefusal> {
    void_reason(raw).map_err(|e| match e {
        SaleRefusal::ReasonTooLong => StockRefusal::ReasonTooLong,
        SaleRefusal::ReasonInvalid => StockRefusal::ReasonInvalid,
        _ => StockRefusal::ReasonRequired,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn goods_received_are_one_or_more_with_an_optional_note() {
        let received =
            |quantity, reason| RecordedMovement::parse(RecordedKind::Received, quantity, reason);
        assert_eq!(received(1, None).unwrap().reason, None);
        assert_eq!(
            received(MAX_UNITS, Some(" Delivery 12 ")).unwrap().reason,
            Some("Delivery 12".to_owned())
        );
        for bad in [0, -1, MAX_UNITS + 1, i64::MIN] {
            assert_eq!(received(bad, None), Err(StockRefusal::QuantityInvalid));
        }
    }

    #[test]
    fn an_adjustment_goes_up_or_down_and_always_says_why() {
        let long = "x".repeat(201);
        let adjusted =
            |quantity, reason| RecordedMovement::parse(RecordedKind::Adjustment, quantity, reason);
        for quantity in [1, -1, MAX_UNITS, -MAX_UNITS] {
            assert_eq!(
                adjusted(quantity, Some("Broken")).unwrap().quantity,
                quantity
            );
        }
        for bad in [0, MAX_UNITS + 1, -MAX_UNITS - 1, i64::MIN] {
            assert_eq!(
                adjusted(bad, Some("Broken")),
                Err(StockRefusal::QuantityInvalid)
            );
        }
        assert_eq!(adjusted(-1, None), Err(StockRefusal::ReasonRequired));
        assert_eq!(adjusted(-1, Some("  ")), Err(StockRefusal::ReasonRequired));
        assert_eq!(adjusted(-1, Some(&long)), Err(StockRefusal::ReasonTooLong));
        assert_eq!(adjusted(-1, Some("a\nb")), Err(StockRefusal::ReasonInvalid));
    }

    #[test]
    fn an_opening_count_is_zero_or_more() {
        assert_eq!(opening_count(0), Ok(0));
        assert_eq!(opening_count(MAX_UNITS), Ok(MAX_UNITS));
        for bad in [-1, MAX_UNITS + 1] {
            assert_eq!(opening_count(bad), Err(StockRefusal::QuantityInvalid));
        }
    }
}
