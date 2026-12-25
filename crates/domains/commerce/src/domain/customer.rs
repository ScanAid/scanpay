//! Customer records (04 §8.2; V24, decided 24 Dec 2026): validated
//! `create_customer` and `update_customer` requests. A record holds a name,
//! an optional phone and an optional note, and nothing else; the table's
//! CHECKs say the same. Nothing here is logged: all of it is personal data.

use scanpay_types::PhoneE164;
use serde::Serialize;

/// The longest name, in characters (Proposed, 05 §2).
const NAME_MAX_CHARS: usize = 80;
/// The longest note, in characters (Proposed, 05 §2).
const NOTE_MAX_CHARS: usize = 200;

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum CustomerError {
    #[error("a customer name is required")]
    NameRequired,
    #[error("the customer name is longer than 80 characters")]
    NameTooLong,
    #[error("the customer name contains a control character")]
    NameHasControlCharacter,
    #[error("not a valid phone number")]
    PhoneInvalid,
    #[error("the note is longer than 200 characters")]
    NoteTooLong,
    #[error("the note contains a control character")]
    NoteHasControlCharacter,
    #[error("confirm the customer was told their details are kept (customer_informed: true)")]
    NotInformed,
    #[error("the version is a positive whole number")]
    VersionInvalid,
    #[error("send at least one field to change")]
    NothingToChange,
}

impl CustomerError {
    /// The API refusal code (400), stable for clients.
    pub fn code(self) -> &'static str {
        match self {
            Self::NameRequired => "customer_name_required",
            Self::NameTooLong => "customer_name_too_long",
            Self::NameHasControlCharacter => "name_has_control_character",
            Self::PhoneInvalid => "invalid_phone",
            Self::NoteTooLong => "customer_note_too_long",
            Self::NoteHasControlCharacter => "note_has_control_character",
            Self::NotInformed => "customer_not_informed",
            Self::VersionInvalid => "version_invalid",
            Self::NothingToChange => "nothing_to_change",
        }
    }
}

fn name(raw: &str) -> Result<String, CustomerError> {
    let name = raw.trim();
    if name.chars().any(char::is_control) {
        return Err(CustomerError::NameHasControlCharacter);
    }
    if name.is_empty() {
        return Err(CustomerError::NameRequired);
    }
    if name.chars().count() > NAME_MAX_CHARS {
        return Err(CustomerError::NameTooLong);
    }
    Ok(name.to_owned())
}

fn phone(raw: &str) -> Result<String, CustomerError> {
    PhoneE164::parse(raw)
        .map(|p| p.as_str().to_owned())
        .map_err(|_| CustomerError::PhoneInvalid)
}

/// A note that is blank is no note.
fn note(raw: &str) -> Result<Option<String>, CustomerError> {
    let note = raw.trim();
    if note.chars().any(char::is_control) {
        return Err(CustomerError::NoteHasControlCharacter);
    }
    if note.is_empty() {
        return Ok(None);
    }
    if note.chars().count() > NOTE_MAX_CHARS {
        return Err(CustomerError::NoteTooLong);
    }
    Ok(Some(note.to_owned()))
}

/// A validated `create_customer` request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NewCustomer {
    name: String,
    phone: Option<String>,
    note: Option<String>,
}

impl NewCustomer {
    /// `customer_informed` must be true: the customer was told the record is
    /// kept (the data-protection basis the API records, V24).
    pub fn parse(
        name_raw: &str,
        phone_raw: Option<&str>,
        note_raw: Option<&str>,
        customer_informed: bool,
    ) -> Result<Self, CustomerError> {
        let name = name(name_raw)?;
        let phone = phone_raw.map(phone).transpose()?;
        let note = note_raw.map(note).transpose()?.flatten();
        if !customer_informed {
            return Err(CustomerError::NotInformed);
        }
        Ok(Self { name, phone, note })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn phone(&self) -> Option<&str> {
        self.phone.as_deref()
    }

    pub fn note(&self) -> Option<&str> {
        self.note.as_deref()
    }

    /// The request in canonical form, for its fingerprint (05 TX-7): version 1
    /// is this struct as JSON, fields in declaration order, the phone
    /// normalised.
    pub fn canonical(&self) -> Vec<u8> {
        serde_json::to_vec(self).expect("strings always serialize")
    }
}

/// The fields `update_customer` may change, as they are or will be.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CustomerFields {
    pub name: String,
    pub phone: Option<String>,
    pub note: Option<String>,
}

/// A validated `update_customer` request: the version the caller last read,
/// and each field to change. A field left out keeps its value; a phone or
/// note sent as `null` (or a blank note) is cleared.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CustomerChange {
    version: i32,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    phone: Option<Option<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    note: Option<Option<String>>,
}

impl CustomerChange {
    pub fn parse(
        version: i64,
        name_raw: Option<&str>,
        phone_raw: Option<Option<&str>>,
        note_raw: Option<Option<&str>>,
    ) -> Result<Self, CustomerError> {
        let version = i32::try_from(version)
            .ok()
            .filter(|v| *v > 0)
            .ok_or(CustomerError::VersionInvalid)?;
        if name_raw.is_none() && phone_raw.is_none() && note_raw.is_none() {
            return Err(CustomerError::NothingToChange);
        }
        Ok(Self {
            version,
            name: name_raw.map(name).transpose()?,
            phone: phone_raw.map(|p| p.map(phone).transpose()).transpose()?,
            note: note_raw
                .map(|n| n.map(note).transpose().map(Option::flatten))
                .transpose()?,
        })
    }

    pub fn version(&self) -> i32 {
        self.version
    }

    /// `current` with this change applied.
    pub fn apply(&self, current: &CustomerFields) -> CustomerFields {
        CustomerFields {
            name: self.name.clone().unwrap_or_else(|| current.name.clone()),
            phone: self.phone.clone().unwrap_or_else(|| current.phone.clone()),
            note: self.note.clone().unwrap_or_else(|| current.note.clone()),
        }
    }

    /// The request in canonical form, for its fingerprint (05 TX-7): version 1
    /// is this struct as JSON, fields in declaration order, a field left out
    /// omitted and a cleared one `null`.
    pub fn canonical(&self) -> Vec<u8> {
        serde_json::to_vec(self).expect("strings and numbers always serialize")
    }
}

/// A validated customer search: part of a name, a phone, both or neither.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CustomerSearch {
    name_part: Option<String>,
    phone: Option<String>,
}

impl CustomerSearch {
    pub fn parse(name_part: Option<&str>, phone_raw: Option<&str>) -> Result<Self, CustomerError> {
        Ok(Self {
            name_part: name_part.map(name).transpose()?,
            phone: phone_raw.map(phone).transpose()?,
        })
    }

    pub fn name_part(&self) -> Option<&str> {
        self.name_part.as_deref()
    }

    pub fn phone(&self) -> Option<&str> {
        self.phone.as_deref()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn v24_a_customer_has_a_name_and_optionally_a_phone_and_a_note() {
        let c = NewCustomer::parse(
            "  Mulenga Banda ",
            Some("0971234567"),
            Some(" prefers SMS receipts "),
            true,
        )
        .unwrap();
        assert_eq!(c.name(), "Mulenga Banda");
        assert_eq!(
            c.phone(),
            Some("+260971234567"),
            "a local number is normalised"
        );
        assert_eq!(c.note(), Some("prefers SMS receipts"));

        let bare = NewCustomer::parse("Walk-in regular", None, None, true).unwrap();
        assert_eq!((bare.phone(), bare.note()), (None, None));
    }

    #[test]
    fn v24_a_blank_note_is_no_note() {
        let c = NewCustomer::parse("Chanda", None, Some("   "), true).unwrap();
        assert_eq!(c.note(), None);
    }

    #[test]
    fn v24_the_customer_must_have_been_told_the_record_is_kept() {
        assert_eq!(
            NewCustomer::parse("Chanda", None, None, false),
            Err(CustomerError::NotInformed)
        );
    }

    #[test]
    fn v24_the_name_phone_and_note_are_checked() {
        assert_eq!(
            NewCustomer::parse("  ", None, None, true),
            Err(CustomerError::NameRequired)
        );
        assert_eq!(
            NewCustomer::parse(&"x".repeat(81), None, None, true),
            Err(CustomerError::NameTooLong)
        );
        assert!(NewCustomer::parse(&"x".repeat(80), None, None, true).is_ok());
        assert_eq!(
            NewCustomer::parse("a\tb", None, None, true),
            Err(CustomerError::NameHasControlCharacter)
        );
        assert_eq!(
            NewCustomer::parse("Chanda", Some("12345"), None, true),
            Err(CustomerError::PhoneInvalid)
        );
        assert_eq!(
            NewCustomer::parse("Chanda", None, Some(&"x".repeat(201)), true),
            Err(CustomerError::NoteTooLong)
        );
        assert!(NewCustomer::parse("Chanda", None, Some(&"x".repeat(200)), true).is_ok());
        assert_eq!(
            NewCustomer::parse("Chanda", None, Some("a\nb"), true),
            Err(CustomerError::NoteHasControlCharacter)
        );
    }

    #[test]
    fn v24_two_spellings_of_one_phone_are_one_request() {
        let a = NewCustomer::parse("Chanda", Some("0971234567"), None, true).unwrap();
        let b = NewCustomer::parse("Chanda", Some("+260 97 123 4567"), None, true).unwrap();
        assert_eq!(
            a.canonical(),
            b.canonical(),
            "same fingerprint, so a retry matches"
        );
    }

    #[test]
    fn v24_a_change_names_the_version_and_at_least_one_field() {
        assert_eq!(
            CustomerChange::parse(0, Some("x"), None, None),
            Err(CustomerError::VersionInvalid)
        );
        assert_eq!(
            CustomerChange::parse(1, None, None, None),
            Err(CustomerError::NothingToChange)
        );
        let change =
            CustomerChange::parse(3, Some(" New name "), Some(None), Some(Some("vip"))).unwrap();
        assert_eq!(change.version(), 3);
        let current = CustomerFields {
            name: "Old".into(),
            phone: Some("+260971234567".into()),
            note: None,
        };
        assert_eq!(
            change.apply(&current),
            CustomerFields {
                name: "New name".into(),
                phone: None,
                note: Some("vip".into()),
            },
            "a phone sent as null is cleared; a field left out keeps its value"
        );
        let keep = CustomerChange::parse(3, Some("Same"), None, None).unwrap();
        assert_eq!(keep.apply(&current).phone, current.phone);
    }

    #[test]
    fn v24_a_search_is_a_name_part_or_a_phone() {
        assert_eq!(
            CustomerSearch::parse(Some("  mul "), None)
                .unwrap()
                .name_part(),
            Some("mul")
        );
        assert_eq!(
            CustomerSearch::parse(None, Some("0971234567"))
                .unwrap()
                .phone(),
            Some("+260971234567")
        );
        assert_eq!(
            CustomerSearch::parse(None, Some("nope")),
            Err(CustomerError::PhoneInvalid)
        );
        assert_eq!(
            CustomerSearch::parse(Some(&"x".repeat(81)), None),
            Err(CustomerError::NameTooLong)
        );
        let none = CustomerSearch::parse(None, None).unwrap();
        assert_eq!((none.name_part(), none.phone()), (None, None));
    }
}
