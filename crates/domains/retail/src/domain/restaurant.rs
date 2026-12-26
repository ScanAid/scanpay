//! Restaurant tables (V5, decided 26 Dec 2026). A table is a named place in
//! a branch, active or closed; whether it is free or has an order open is
//! read from its orders, never stored. Names are plain: no floor plans.

/// The longest table name, in characters (the column's CHECK says the same).
const NAME_MAX_CHARS: usize = 40;

/// A table's name, trimmed, 1 to 40 characters, no control characters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableName(String);

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum TableError {
    #[error("a table needs a name")]
    NameRequired,
    #[error("a table name is at most 40 characters")]
    NameTooLong,
    #[error("a table name can't contain a control character")]
    NameHasControlCharacter,
}

impl TableError {
    /// The API refusal code (400), stable for clients.
    pub fn code(self) -> &'static str {
        match self {
            Self::NameRequired => "table_name_required",
            Self::NameTooLong => "table_name_too_long",
            Self::NameHasControlCharacter => "table_name_has_control_character",
        }
    }
}

impl TableName {
    pub fn parse(raw: &str) -> Result<Self, TableError> {
        let trimmed = raw.trim();
        if trimmed.chars().any(char::is_control) {
            return Err(TableError::NameHasControlCharacter);
        }
        let length = trimmed.chars().count();
        if length == 0 {
            return Err(TableError::NameRequired);
        }
        if length > NAME_MAX_CHARS {
            return Err(TableError::NameTooLong);
        }
        Ok(Self(trimmed.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_table_name_is_trimmed() {
        assert_eq!(TableName::parse("  Patio 2 ").unwrap().as_str(), "Patio 2");
    }

    #[test]
    fn a_table_name_is_required_and_at_most_40_characters() {
        assert_eq!(TableName::parse("   "), Err(TableError::NameRequired));
        assert_eq!(TableName::parse(""), Err(TableError::NameRequired));
        assert!(TableName::parse(&"é".repeat(40)).is_ok());
        assert_eq!(
            TableName::parse(&"a".repeat(41)),
            Err(TableError::NameTooLong)
        );
    }

    #[test]
    fn a_table_name_may_not_hold_a_control_character() {
        for bad in ["T\n1", "T1\u{7}", "\tT1\u{0}"] {
            assert_eq!(
                TableName::parse(bad),
                Err(TableError::NameHasControlCharacter),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn each_table_error_has_a_stable_api_code() {
        for (err, code) in [
            (TableError::NameRequired, "table_name_required"),
            (TableError::NameTooLong, "table_name_too_long"),
            (
                TableError::NameHasControlCharacter,
                "table_name_has_control_character",
            ),
        ] {
            assert_eq!(err.code(), code);
        }
    }
}
