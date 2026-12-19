//! Tills (04 §8.4): a validated `create_till` request. The code appears in
//! receipt numbers (V28), so it is short and upper case; the table's CHECKs
//! say the same.

use serde::Serialize;

/// The longest till name, in characters (Proposed, 05 §2).
const NAME_MAX_CHARS: usize = 80;
/// The longest till code (Proposed, 05 §2).
const CODE_MAX_CHARS: usize = 8;

/// A validated `create_till` request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NewTill {
    code: String,
    name: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum TillError {
    #[error("a till code is 1 to 8 letters or digits")]
    CodeInvalid,
    #[error("a till name is required")]
    NameRequired,
    #[error("the till name is longer than 80 characters")]
    NameTooLong,
    #[error("the till name contains a control character")]
    ControlCharacter,
}

impl TillError {
    /// The API refusal code (400), stable for clients.
    pub fn code(self) -> &'static str {
        match self {
            Self::CodeInvalid => "till_code_invalid",
            Self::NameRequired => "till_name_required",
            Self::NameTooLong => "till_name_too_long",
            Self::ControlCharacter => "name_has_control_character",
        }
    }
}

impl NewTill {
    /// Trims both; the code is upper-cased, so `t01` and `T01` are one code.
    pub fn parse(code: &str, name: &str) -> Result<Self, TillError> {
        let code = code.trim().to_ascii_uppercase();
        if code.is_empty()
            || code.chars().count() > CODE_MAX_CHARS
            || !code
                .chars()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
        {
            return Err(TillError::CodeInvalid);
        }
        let name = name.trim();
        if name.chars().any(char::is_control) {
            return Err(TillError::ControlCharacter);
        }
        if name.is_empty() {
            return Err(TillError::NameRequired);
        }
        if name.chars().count() > NAME_MAX_CHARS {
            return Err(TillError::NameTooLong);
        }
        Ok(Self {
            code,
            name: name.to_owned(),
        })
    }

    pub fn code(&self) -> &str {
        &self.code
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// The request in canonical form, for its fingerprint (05 TX-7):
    /// version 1 is this struct as JSON, fields in declaration order.
    pub fn canonical(&self) -> Vec<u8> {
        serde_json::to_vec(self).expect("two strings always serialize")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_code_is_trimmed_and_upper_cased() {
        let till = NewTill::parse("  t01 ", " Front counter ").unwrap();
        assert_eq!((till.code(), till.name()), ("T01", "Front counter"));
    }

    #[test]
    fn a_code_is_one_to_eight_letters_or_digits() {
        assert!(NewTill::parse("A", "x").is_ok());
        assert!(NewTill::parse("ABCD1234", "x").is_ok());
        for bad in ["", "   ", "T-01", "T 01", "ABCDE1234", "Tö1"] {
            assert_eq!(
                NewTill::parse(bad, "x"),
                Err(TillError::CodeInvalid),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn a_name_is_required_short_and_printable() {
        assert_eq!(NewTill::parse("T1", "  "), Err(TillError::NameRequired));
        assert_eq!(
            NewTill::parse("T1", &"x".repeat(81)),
            Err(TillError::NameTooLong)
        );
        assert!(NewTill::parse("T1", &"é".repeat(80)).is_ok());
        assert_eq!(
            NewTill::parse("T1", "a\u{7}b"),
            Err(TillError::ControlCharacter)
        );
    }

    #[test]
    fn the_canonical_form_is_stable_and_follows_the_parsed_values() {
        let a = NewTill::parse("t01", "Front").unwrap();
        let b = NewTill::parse("T01 ", " Front").unwrap();
        assert_eq!(a.canonical(), b.canonical());
        assert_eq!(a.canonical(), br#"{"code":"T01","name":"Front"}"#);
    }

    #[test]
    fn refusal_codes_are_stable() {
        assert_eq!(TillError::CodeInvalid.code(), "till_code_invalid");
        assert_eq!(TillError::NameRequired.code(), "till_name_required");
        assert_eq!(TillError::NameTooLong.code(), "till_name_too_long");
        assert_eq!(
            TillError::ControlCharacter.code(),
            "name_has_control_character"
        );
    }
}
