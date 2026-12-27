//! Restaurant modifiers (V5, decided 26 Dec 2026; the rules chosen by
//! Mwapsam the same day). An organization keeps a list of modifiers, each a
//! name and a price change of zero or more a unit; a line carries up to 10 of
//! them, each once, priced as the list had it when chosen. A unit with its
//! modifiers stays within K1,000,000. Modifiers are not stock items.

use uuid::Uuid;

/// The longest modifier name, in characters (the column's CHECK says the same).
const NAME_MAX_CHARS: usize = 60;
/// The most a modifier adds to a unit: K100,000.
pub const MAX_PRICE_CHANGE_MINOR: i64 = 10_000_000;
/// The most modifiers one line carries.
pub const MAX_MODIFIERS: usize = 10;
/// The most a unit costs with its modifiers: K1,000,000.
pub const MAX_UNIT_PRICE_MINOR: i64 = 100_000_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ModifierRefusal {
    #[error("a modifier needs a name")]
    NameRequired,
    #[error("a modifier name is at most 60 characters")]
    NameTooLong,
    #[error("a modifier name can't contain a control character")]
    NameHasControlCharacter,
    #[error("a price change is 0 to K100,000")]
    PriceChangeInvalid,
    #[error("a line carries at most 10 modifiers")]
    TooManyModifiers,
    #[error("a line carries each modifier once")]
    ModifierRepeated,
    #[error("a unit with its modifiers costs at most K1,000,000")]
    UnitPriceTooHigh,
}

impl ModifierRefusal {
    /// The API refusal code, stable for clients.
    pub fn code(self) -> &'static str {
        match self {
            Self::NameRequired => "modifier_name_required",
            Self::NameTooLong => "modifier_name_too_long",
            Self::NameHasControlCharacter => "modifier_name_has_control_character",
            Self::PriceChangeInvalid => "price_change_invalid",
            Self::TooManyModifiers => "too_many_modifiers",
            Self::ModifierRepeated => "modifier_repeated",
            Self::UnitPriceTooHigh => "unit_price_too_high",
        }
    }
}

/// A modifier's name, trimmed, 1 to 60 characters, no control characters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModifierName(String);

impl ModifierName {
    pub fn parse(raw: &str) -> Result<Self, ModifierRefusal> {
        let trimmed = raw.trim();
        if trimmed.chars().any(char::is_control) {
            return Err(ModifierRefusal::NameHasControlCharacter);
        }
        let length = trimmed.chars().count();
        if length == 0 {
            return Err(ModifierRefusal::NameRequired);
        }
        if length > NAME_MAX_CHARS {
            return Err(ModifierRefusal::NameTooLong);
        }
        Ok(Self(trimmed.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// A modifier's price change a unit, in ngwee: 0 to K100,000.
pub fn price_change(minor: i64) -> Result<i64, ModifierRefusal> {
    if (0..=MAX_PRICE_CHANGE_MINOR).contains(&minor) {
        Ok(minor)
    } else {
        Err(ModifierRefusal::PriceChangeInvalid)
    }
}

/// The modifiers chosen for a line: at most 10, each once.
pub fn check_modifier_ids(ids: &[Uuid]) -> Result<(), ModifierRefusal> {
    if ids.len() > MAX_MODIFIERS {
        return Err(ModifierRefusal::TooManyModifiers);
    }
    let mut seen = ids.to_vec();
    seen.sort_unstable();
    seen.dedup();
    if seen.len() != ids.len() {
        return Err(ModifierRefusal::ModifierRepeated);
    }
    Ok(())
}

/// A unit's price with its modifiers: its product's price plus their
/// changes, at most K1,000,000.
pub fn unit_price_with(base_minor: i64, changes: &[i64]) -> Result<i64, ModifierRefusal> {
    changes
        .iter()
        .try_fold(base_minor, |unit, change| unit.checked_add(*change))
        .filter(|unit| *unit <= MAX_UNIT_PRICE_MINOR)
        .ok_or(ModifierRefusal::UnitPriceTooHigh)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_modifier_name_is_trimmed_required_plain_and_at_most_60_characters() {
        assert_eq!(
            ModifierName::parse("  Extra cheese ").unwrap().as_str(),
            "Extra cheese"
        );
        assert_eq!(
            ModifierName::parse("  "),
            Err(ModifierRefusal::NameRequired)
        );
        assert!(ModifierName::parse(&"é".repeat(60)).is_ok());
        assert_eq!(
            ModifierName::parse(&"a".repeat(61)),
            Err(ModifierRefusal::NameTooLong)
        );
        assert_eq!(
            ModifierName::parse("No\nonion"),
            Err(ModifierRefusal::NameHasControlCharacter)
        );
    }

    #[test]
    fn a_price_change_is_zero_to_k100_000() {
        assert_eq!(price_change(0), Ok(0));
        assert_eq!(price_change(10_000_000), Ok(10_000_000));
        assert_eq!(price_change(-1), Err(ModifierRefusal::PriceChangeInvalid));
        assert_eq!(
            price_change(10_000_001),
            Err(ModifierRefusal::PriceChangeInvalid)
        );
    }

    #[test]
    fn a_line_carries_at_most_10_modifiers_each_once() {
        let ids: Vec<Uuid> = (0..10).map(|_| Uuid::now_v7()).collect();
        assert_eq!(check_modifier_ids(&ids), Ok(()));
        assert_eq!(check_modifier_ids(&[]), Ok(()));
        let mut eleven = ids.clone();
        eleven.push(Uuid::now_v7());
        assert_eq!(
            check_modifier_ids(&eleven),
            Err(ModifierRefusal::TooManyModifiers)
        );
        assert_eq!(
            check_modifier_ids(&[ids[0], ids[1], ids[0]]),
            Err(ModifierRefusal::ModifierRepeated)
        );
    }

    #[test]
    fn a_unit_is_its_products_price_plus_its_modifiers_within_k1_000_000() {
        assert_eq!(unit_price_with(5_000, &[]), Ok(5_000));
        assert_eq!(unit_price_with(5_000, &[500, 0]), Ok(5_500));
        assert_eq!(unit_price_with(99_999_500, &[500]), Ok(100_000_000));
        assert_eq!(
            unit_price_with(99_999_600, &[500]),
            Err(ModifierRefusal::UnitPriceTooHigh)
        );
    }
}
