//! Branches (04 §8.0.2; U6, decided 23 Dec 2026): validated `create_branch`
//! and `rename_branch` requests. A branch code is short and upper case, like a
//! till's; the table's CHECKs say the same.

use scanpay_types::PhoneE164;
use serde::Serialize;

/// The longest branch name, in characters (Proposed, 05 §2).
const NAME_MAX_CHARS: usize = 80;
/// The longest branch code (Proposed, 05 §2).
const CODE_MAX_CHARS: usize = 8;
/// The longest branch address, in characters (Proposed, 05 §2).
const ADDRESS_MAX_CHARS: usize = 200;

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum BranchError {
    #[error("a branch code is 1 to 8 letters or digits")]
    CodeInvalid,
    #[error("a branch name is required")]
    NameRequired,
    #[error("the branch name is longer than 80 characters")]
    NameTooLong,
    #[error("the branch name contains a control character")]
    ControlCharacter,
    #[error("an address can't be blank; send null to remove it")]
    AddressRequired,
    #[error("the address is longer than 200 characters")]
    AddressTooLong,
    #[error("the address contains a control character")]
    AddressControlCharacter,
}

impl BranchError {
    /// The API refusal code (400), stable for clients.
    pub fn code(self) -> &'static str {
        match self {
            Self::CodeInvalid => "branch_code_invalid",
            Self::NameRequired => "branch_name_required",
            Self::NameTooLong => "branch_name_too_long",
            Self::ControlCharacter => "name_has_control_character",
            Self::AddressRequired => "branch_address_required",
            Self::AddressTooLong => "branch_address_too_long",
            Self::AddressControlCharacter => "address_has_control_character",
        }
    }
}

fn parse_name(name: &str) -> Result<String, BranchError> {
    let name = name.trim();
    if name.chars().any(char::is_control) {
        return Err(BranchError::ControlCharacter);
    }
    if name.is_empty() {
        return Err(BranchError::NameRequired);
    }
    if name.chars().count() > NAME_MAX_CHARS {
        return Err(BranchError::NameTooLong);
    }
    Ok(name.to_owned())
}

/// A validated `create_branch` request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NewBranch {
    code: String,
    name: String,
}

impl NewBranch {
    /// Trims both; the code is upper-cased, so `kw1` and `KW1` are one code.
    pub fn parse(code: &str, name: &str) -> Result<Self, BranchError> {
        let code = code.trim().to_ascii_uppercase();
        if code.is_empty()
            || code.chars().count() > CODE_MAX_CHARS
            || !code
                .chars()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
        {
            return Err(BranchError::CodeInvalid);
        }
        Ok(Self {
            code,
            name: parse_name(name)?,
        })
    }

    pub fn code(&self) -> &str {
        &self.code
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// The request in canonical form, for its fingerprint (05 TX-7): version 1
    /// is this struct as JSON, fields in declaration order.
    pub fn canonical(&self) -> Vec<u8> {
        serde_json::to_vec(self).expect("two strings always serialize")
    }
}

/// A validated new branch name for `rename_branch`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct BranchName(String);

impl BranchName {
    pub fn parse(name: &str) -> Result<Self, BranchError> {
        parse_name(name).map(Self)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// A branch's address as its receipts print it: one line, trimmed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct BranchAddress(String);

impl BranchAddress {
    pub fn parse(address: &str) -> Result<Self, BranchError> {
        let address = address.trim();
        if address.is_empty() {
            return Err(BranchError::AddressRequired);
        }
        if address.chars().any(char::is_control) {
            return Err(BranchError::AddressControlCharacter);
        }
        if address.chars().count() > ADDRESS_MAX_CHARS {
            return Err(BranchError::AddressTooLong);
        }
        Ok(Self(address.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Changes to a branch's contact details (slice 2d). The outer `None` leaves
/// a detail as it is; `Some(None)` removes it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ContactChange {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub phone: Option<Option<PhoneE164>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub address: Option<Option<BranchAddress>>,
}

impl ContactChange {
    pub fn is_empty(&self) -> bool {
        self.phone.is_none() && self.address.is_none()
    }
}

/// A validated `update_branch` request: at least one change.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BranchChange {
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<BranchName>,
    #[serde(flatten)]
    contact: ContactChange,
}

impl BranchChange {
    /// `None` if nothing changes.
    pub fn new(name: Option<BranchName>, contact: ContactChange) -> Option<Self> {
        (name.is_some() || !contact.is_empty()).then_some(Self { name, contact })
    }

    pub fn name(&self) -> Option<&BranchName> {
        self.name.as_ref()
    }

    pub fn contact(&self) -> &ContactChange {
        &self.contact
    }

    /// The request in canonical form, for its fingerprint (05 TX-7).
    pub fn canonical(&self) -> Vec<u8> {
        serde_json::to_vec(self).expect("strings always serialize")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_code_is_trimmed_and_upper_cased() {
        let branch = NewBranch::parse("  kw1 ", " Kitwe ").unwrap();
        assert_eq!((branch.code(), branch.name()), ("KW1", "Kitwe"));
    }

    #[test]
    fn a_code_is_one_to_eight_letters_or_digits() {
        assert!(NewBranch::parse("A", "x").is_ok());
        assert!(NewBranch::parse("ABCD1234", "x").is_ok());
        for bad in ["", "   ", "K-1", "K 1", "ABCDE1234", "Kö1"] {
            assert_eq!(
                NewBranch::parse(bad, "x"),
                Err(BranchError::CodeInvalid),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn a_name_is_required_short_and_printable() {
        assert_eq!(BranchName::parse("  "), Err(BranchError::NameRequired));
        assert_eq!(
            BranchName::parse(&"x".repeat(81)),
            Err(BranchError::NameTooLong)
        );
        assert!(BranchName::parse(&"x".repeat(80)).is_ok());
        assert_eq!(
            BranchName::parse("a\tb"),
            Err(BranchError::ControlCharacter)
        );
        assert_eq!(BranchName::parse(" Kitwe ").unwrap().as_str(), "Kitwe");
    }

    #[test]
    fn an_address_is_trimmed_short_and_printable() {
        assert_eq!(BranchAddress::parse(" Plot 5 ").unwrap().as_str(), "Plot 5");
        assert!(BranchAddress::parse(&"é".repeat(200)).is_ok());
        for (bad, error) in [
            ("  ".to_owned(), BranchError::AddressRequired),
            ("x".repeat(201), BranchError::AddressTooLong),
            ("a\nb".to_owned(), BranchError::AddressControlCharacter),
        ] {
            assert_eq!(BranchAddress::parse(&bad), Err(error));
        }
    }

    #[test]
    fn a_change_tells_leaving_a_detail_from_removing_it() {
        assert_eq!(BranchChange::new(None, ContactChange::default()), None);
        let change = |contact| BranchChange::new(None, contact).unwrap().canonical();
        let removed = change(ContactChange {
            phone: Some(None),
            ..Default::default()
        });
        assert_eq!(removed, br#"{"phone":null}"#);
        let address = change(ContactChange {
            address: Some(Some(BranchAddress::parse("Plot 5").unwrap())),
            ..Default::default()
        });
        assert_eq!(address, br#"{"address":"Plot 5"}"#);
    }
}
