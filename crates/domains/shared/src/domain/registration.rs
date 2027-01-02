//! ScanPay registers businesses (decided by Mwapsam 27 Dec 2026): a staff
//! member with `register_business` creates the organization for its owner's
//! phone, with its TPIN, and the owner accepts the founding claim when they
//! sign in. Pure rules only.

use scanpay_types::PhoneE164;
use serde::Serialize;

use super::{
    NewOrganization,
    branch::{BranchAddress, ContactChange},
};

/// How long a founding claim waits for its owner, in days.
pub const CLAIM_VALID_DAYS: i32 = 30;

/// A Zambia Revenue Authority TPIN: exactly 10 digits. Only its format is
/// checked; ZRA's register is not consulted (V26 Open).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct Tpin(String);

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("a TPIN is 10 digits")]
pub struct InvalidTpin;

impl InvalidTpin {
    /// The API refusal code (400), stable for clients.
    pub fn code(self) -> &'static str {
        "invalid_tpin"
    }
}

impl Tpin {
    /// Trims surrounding whitespace; anything but 10 ASCII digits is refused.
    pub fn parse(input: &str) -> Result<Self, InvalidTpin> {
        let trimmed = input.trim();
        if trimmed.len() == 10 && trimmed.bytes().all(|b| b.is_ascii_digit()) {
            Ok(Self(trimmed.to_owned()))
        } else {
            Err(InvalidTpin)
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// A validated `create_organization` request by ScanPay staff: the
/// organization, its owner's phone and its TPIN.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Registration {
    organization: NewOrganization,
    owner_phone: PhoneE164,
    tpin: Tpin,
    /// The first branch's (slice 2d). Left out of the canonical form when
    /// not given, so earlier requests keep their fingerprint.
    #[serde(skip_serializing_if = "Option::is_none")]
    branch_phone: Option<PhoneE164>,
    #[serde(skip_serializing_if = "Option::is_none")]
    branch_address: Option<BranchAddress>,
}

impl Registration {
    pub fn new(organization: NewOrganization, owner_phone: PhoneE164, tpin: Tpin) -> Self {
        Self {
            organization,
            owner_phone,
            tpin,
            branch_phone: None,
            branch_address: None,
        }
    }

    /// With the first branch's phone and address, either of them optional.
    pub fn with_first_branch(
        mut self,
        phone: Option<PhoneE164>,
        address: Option<BranchAddress>,
    ) -> Self {
        self.branch_phone = phone;
        self.branch_address = address;
        self
    }

    pub fn branch_phone(&self) -> Option<&PhoneE164> {
        self.branch_phone.as_ref()
    }

    pub fn branch_address(&self) -> Option<&BranchAddress> {
        self.branch_address.as_ref()
    }

    pub fn organization(&self) -> &NewOrganization {
        &self.organization
    }

    pub fn owner_phone(&self) -> &PhoneE164 {
        &self.owner_phone
    }

    pub fn tpin(&self) -> &Tpin {
        &self.tpin
    }

    /// The request in canonical form, for its fingerprint (05 TX-7):
    /// version 2 of `create_organization` is this struct as JSON.
    pub fn canonical(&self) -> Vec<u8> {
        serde_json::to_vec(self).expect("strings always serialize")
    }
}

/// The longest reason for cancelling a founding claim, in characters (the
/// table's CHECK says the same).
const END_REASON_MAX_CHARS: usize = 500;

/// Why a staff member cancelled a founding claim, kept on the claim.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct EndReason(String);

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum EndReasonError {
    #[error("a reason is required")]
    Required,
    #[error("the reason is longer than 500 characters")]
    TooLong,
    #[error("the reason contains a control character")]
    ControlCharacter,
}

impl EndReasonError {
    /// The API refusal code (400), stable for clients.
    pub fn code(self) -> &'static str {
        match self {
            Self::Required => "reason_required",
            Self::TooLong => "reason_too_long",
            Self::ControlCharacter => "reason_has_control_character",
        }
    }
}

impl EndReason {
    /// Trimmed; blank is refused.
    pub fn parse(raw: &str) -> Result<Self, EndReasonError> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(EndReasonError::Required);
        }
        if trimmed.chars().any(char::is_control) {
            return Err(EndReasonError::ControlCharacter);
        }
        if trimmed.chars().count() > END_REASON_MAX_CHARS {
            return Err(EndReasonError::TooLong);
        }
        Ok(Self(trimmed.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// A staff correction of a registration not yet accepted: the names and
/// product (`NewOrganization`) and the TPIN, all replaced, and the first
/// branch's contact details, changed only where named (slice 2d).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Correction {
    organization: NewOrganization,
    tpin: Tpin,
    #[serde(skip_serializing_if = "ContactChange::is_empty")]
    first_branch: ContactChange,
}

impl Correction {
    pub fn new(organization: NewOrganization, tpin: Tpin) -> Self {
        Self {
            organization,
            tpin,
            first_branch: ContactChange::default(),
        }
    }

    pub fn with_first_branch(mut self, change: ContactChange) -> Self {
        self.first_branch = change;
        self
    }

    pub fn first_branch(&self) -> &ContactChange {
        &self.first_branch
    }

    pub fn organization(&self) -> &NewOrganization {
        &self.organization
    }

    pub fn tpin(&self) -> &Tpin {
        &self.tpin
    }

    /// The request in canonical form, for its fingerprint (05 TX-7).
    pub fn canonical(&self) -> Vec<u8> {
        serde_json::to_vec(self).expect("strings always serialize")
    }
}

#[cfg(test)]
mod tests {
    use scanpay_types::Product;

    use super::*;

    fn registration(phone: &str, tpin: &str) -> Registration {
        Registration::new(
            NewOrganization::parse("Kabwe Traders", None).unwrap(),
            PhoneE164::parse(phone).unwrap(),
            Tpin::parse(tpin).unwrap(),
        )
    }

    #[test]
    fn a_tpin_is_exactly_ten_digits_after_trimming() {
        assert_eq!(Tpin::parse(" 1002003004 ").unwrap().as_str(), "1002003004");
        for bad in [
            "",
            "100200300",
            "10020030045",
            "10020030a4",
            "1002 003004",
            "１００２００３００４",
        ] {
            assert_eq!(Tpin::parse(bad), Err(InvalidTpin), "{bad}");
        }
        assert_eq!(InvalidTpin.code(), "invalid_tpin");
    }

    #[test]
    fn the_canonical_form_covers_the_owner_phone_and_the_tpin() {
        let a = registration("+260971000001", "1002003004");
        assert_eq!(
            a.canonical(),
            registration("0971000001", "1002003004").canonical()
        );
        assert_ne!(
            a.canonical(),
            registration("+260971000002", "1002003004").canonical()
        );
        assert_ne!(
            a.canonical(),
            registration("+260971000001", "1002003005").canonical()
        );
        let cafe = Registration::new(
            a.organization().clone().with_product(Product::Restaurant),
            a.owner_phone().clone(),
            a.tpin().clone(),
        );
        assert_ne!(a.canonical(), cafe.canonical());
    }

    #[test]
    fn a_reason_is_trimmed_required_and_at_most_500_characters() {
        assert_eq!(
            EndReason::parse("  wrong number ").unwrap().as_str(),
            "wrong number"
        );
        assert_eq!(EndReason::parse("   "), Err(EndReasonError::Required));
        assert!(EndReason::parse(&"é".repeat(500)).is_ok());
        assert_eq!(
            EndReason::parse(&"a".repeat(501)),
            Err(EndReasonError::TooLong)
        );
        assert_eq!(
            EndReason::parse("a\nb"),
            Err(EndReasonError::ControlCharacter)
        );
        for (err, code) in [
            (EndReasonError::Required, "reason_required"),
            (EndReasonError::TooLong, "reason_too_long"),
            (
                EndReasonError::ControlCharacter,
                "reason_has_control_character",
            ),
        ] {
            assert_eq!(err.code(), code);
        }
    }

    #[test]
    fn a_corrections_canonical_form_covers_names_product_and_tpin() {
        let base = Correction::new(
            NewOrganization::parse("Kabwe Traders", None).unwrap(),
            Tpin::parse("1002003004").unwrap(),
        );
        let renamed = Correction::new(
            NewOrganization::parse("Kabwe Traders Ltd", None).unwrap(),
            Tpin::parse("1002003004").unwrap(),
        );
        let cafe = Correction::new(
            base.organization()
                .clone()
                .with_product(Product::Restaurant),
            base.tpin().clone(),
        );
        let other_tpin = Correction::new(
            base.organization().clone(),
            Tpin::parse("1002003005").unwrap(),
        );
        for other in [renamed, cafe, other_tpin] {
            assert_ne!(base.canonical(), other.canonical());
        }
    }
}
