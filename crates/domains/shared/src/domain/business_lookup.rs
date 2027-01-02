//! How ScanPay staff find the business of an Owner they act on (slice S;
//! decided by Mwapsam 2 Jan 2027): by its exact TPIN, or by the number an
//! active Owner signs in with. Never by part of either, nor by name, so
//! nobody browses businesses.

use scanpay_types::PhoneE164;

use super::registration::Tpin;

/// The most businesses one lookup returns; several can share a TPIN (approved
/// by Mwapsam 2 Jan 2027).
pub const MAX_FOUND: usize = 20;

/// What to look a business up by.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BusinessLookup {
    Tpin(Tpin),
    OwnerPhone(PhoneE164),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum InvalidLookup {
    #[error("send either tpin or owner_phone")]
    NotOne,
    #[error("a TPIN is 10 digits")]
    Tpin,
    #[error("the phone is an E.164 number, such as +260971234567")]
    Phone,
}

impl InvalidLookup {
    /// The API refusal code (400), stable for clients.
    pub fn code(self) -> &'static str {
        match self {
            Self::NotOne => "invalid_request",
            Self::Tpin => "invalid_tpin",
            Self::Phone => "invalid_phone",
        }
    }
}

impl BusinessLookup {
    pub fn new(tpin: Option<&str>, owner_phone: Option<&str>) -> Result<Self, InvalidLookup> {
        match (tpin, owner_phone) {
            (Some(tpin), None) => Tpin::parse(tpin)
                .map(Self::Tpin)
                .map_err(|_| InvalidLookup::Tpin),
            (None, Some(phone)) => PhoneE164::parse(phone)
                .map(Self::OwnerPhone)
                .map_err(|_| InvalidLookup::Phone),
            _ => Err(InvalidLookup::NotOne),
        }
    }

    /// What it was looked up by, without the value, for the audit record.
    pub fn by(&self) -> &'static str {
        match self {
            Self::Tpin(_) => "tpin",
            Self::OwnerPhone(_) => "owner phone",
        }
    }

    pub fn value(&self) -> &str {
        match self {
            Self::Tpin(tpin) => tpin.as_str(),
            Self::OwnerPhone(phone) => phone.as_str(),
        }
    }
}
