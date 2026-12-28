//! ScanPay staff scopes (04 §8.0, CR-11; decided by Mwapsam 27 Dec 2026):
//! what a staff member may do outside any organization. Neither implies the
//! other.

use serde::Serialize;

/// Days a staff invitation stays open (as an organization invitation).
pub const INVITATION_VALID_DAYS: i32 = 7;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StaffScope {
    /// Register a business for its owner's phone (slice R).
    RegisterBusiness,
    /// Staff actions on Owners (slice S, not built).
    ManageOwners,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("a staff scope is register_business or manage_owners")]
pub struct InvalidScope;

impl InvalidScope {
    /// The API refusal code (400), stable for clients.
    pub fn code(self) -> &'static str {
        "invalid_scope"
    }
}

impl StaffScope {
    /// Exactly one of the two names; nothing is trimmed or folded.
    pub fn parse(input: &str) -> Result<Self, InvalidScope> {
        match input {
            "register_business" => Ok(Self::RegisterBusiness),
            "manage_owners" => Ok(Self::ManageOwners),
            _ => Err(InvalidScope),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::RegisterBusiness => "register_business",
            Self::ManageOwners => "manage_owners",
        }
    }
}
