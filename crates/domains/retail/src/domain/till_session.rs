//! Till session rules with no I/O (04 §8.4; POS-01; DEC-37's safe default,
//! decided for Phase 1 by Mwapsam 18 Dec 2026): cash amounts as entered, and
//! what a count does to a session. The table's trigger refuses the same
//! transitions.

use scanpay_types::{Currency, Money};

/// Why a cash amount was refused at the edge, with its API code (400).
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum CashError {
    #[error("a cash amount is never negative")]
    Negative,
    #[error("only ZMW is accepted")]
    Currency,
}

impl CashError {
    pub fn code(self) -> &'static str {
        match self {
            Self::Negative => "amount_negative",
            Self::Currency => "unsupported_currency",
        }
    }
}

/// A float or a count: whole ngwee, zero or more, in a supported currency.
pub fn cash_amount(amount_minor: i64, currency: &str) -> Result<Money, CashError> {
    let currency: Currency = currency.parse().map_err(|_| CashError::Currency)?;
    if amount_minor < 0 {
        return Err(CashError::Negative);
    }
    Ok(Money::new(amount_minor, currency))
}

/// A till session's state (`retail.till_sessions.state`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TillSessionState {
    Open,
    /// Counted with a variance, waiting for its approval (workflow). No sales.
    Counting,
    Closed,
}

impl TillSessionState {
    pub fn parse(state: &str) -> Option<Self> {
        match state {
            "open" => Some(Self::Open),
            "counting" => Some(Self::Counting),
            "closed" => Some(Self::Closed),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Counting => "counting",
            Self::Closed => "closed",
        }
    }

    /// The state after a count with `variance_minor` (counted − expected):
    /// none closes the session; any holds it in counting, because every
    /// variance needs approval and approval isn't built (DEC-37). A closed
    /// session takes no count (`session_closed`).
    pub fn after_count(self, variance_minor: i64) -> Result<Self, &'static str> {
        match self {
            Self::Closed => Err("session_closed"),
            Self::Open | Self::Counting if variance_minor == 0 => Ok(Self::Closed),
            Self::Open | Self::Counting => Ok(Self::Counting),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cash_amount_is_whole_ngwee_zero_or_more_in_zmw() {
        assert_eq!(cash_amount(0, "ZMW"), Ok(Money::zero(Currency::Zmw)));
        assert_eq!(cash_amount(50_000, "ZMW").unwrap().amount_minor(), 50_000);
        assert_eq!(cash_amount(-1, "ZMW"), Err(CashError::Negative));
        assert_eq!(cash_amount(100, "USD"), Err(CashError::Currency));
        assert_eq!(cash_amount(100, "zmw"), Err(CashError::Currency));
        assert_eq!(CashError::Negative.code(), "amount_negative");
        assert_eq!(CashError::Currency.code(), "unsupported_currency");
    }

    #[test]
    fn a_count_with_no_variance_closes_and_any_variance_holds_in_counting() {
        use TillSessionState::*;
        assert_eq!(Open.after_count(0), Ok(Closed));
        assert_eq!(Open.after_count(-100), Ok(Counting));
        assert_eq!(Open.after_count(1), Ok(Counting));
        assert_eq!(Counting.after_count(-100), Ok(Counting));
        assert_eq!(Counting.after_count(0), Ok(Closed));
        assert_eq!(Closed.after_count(0), Err("session_closed"));
    }

    #[test]
    fn states_round_trip_through_their_names() {
        for state in [
            TillSessionState::Open,
            TillSessionState::Counting,
            TillSessionState::Closed,
        ] {
            assert_eq!(TillSessionState::parse(state.as_str()), Some(state));
        }
        assert_eq!(TillSessionState::parse("voided"), None);
    }
}
