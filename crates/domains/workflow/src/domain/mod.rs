//! Pure domain logic for `workflow`: types, state machines, policy rules. No I/O.

/// The longest decision reason, in characters (the column allows 500).
pub const REASON_MAX: usize = 500;

/// Why a reason is refused; `code` is the API's refusal code.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ReasonError {
    #[error("a decision needs a reason")]
    Required,
    #[error("a decision reason is at most 500 characters")]
    TooLong,
    #[error("a decision reason can't contain control characters")]
    Invalid,
}

impl ReasonError {
    pub fn code(self) -> &'static str {
        match self {
            Self::Required => "reason_required",
            Self::TooLong => "reason_too_long",
            Self::Invalid => "reason_invalid",
        }
    }
}

/// The reason an approver gives for a decision (R9): trimmed, not blank, at
/// most [`REASON_MAX`] characters, no control characters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reason(String);

impl Reason {
    pub fn parse(raw: &str) -> Result<Self, ReasonError> {
        let reason = raw.trim();
        if reason.is_empty() {
            return Err(ReasonError::Required);
        }
        if reason.chars().count() > REASON_MAX {
            return Err(ReasonError::TooLong);
        }
        if reason.chars().any(char::is_control) {
            return Err(ReasonError::Invalid);
        }
        Ok(Self(reason.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}
