//! Branches (04 §8.0.2; U6, decided 23 Dec 2026): validated `create_branch`
//! and `rename_branch` requests. A branch code is short and upper case, like a
//! till's; the table's CHECKs say the same.

use serde::Serialize;

/// The longest branch name, in characters (Proposed, 05 §2).
const NAME_MAX_CHARS: usize = 80;
/// The longest branch code (Proposed, 05 §2).
const CODE_MAX_CHARS: usize = 8;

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
}

impl BranchError {
    /// The API refusal code (400), stable for clients.
    pub fn code(self) -> &'static str {
        match self {
            Self::CodeInvalid => "branch_code_invalid",
            Self::NameRequired => "branch_name_required",
            Self::NameTooLong => "branch_name_too_long",
            Self::ControlCharacter => "name_has_control_character",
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
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BranchName(String);

impl BranchName {
    pub fn parse(name: &str) -> Result<Self, BranchError> {
        parse_name(name).map(Self)
    }

    pub fn as_str(&self) -> &str {
        &self.0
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
}
