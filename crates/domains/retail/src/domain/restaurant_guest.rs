//! Ordering by a restaurant's guests (04 §8.4; V32, M3, decided by Mwapsam
//! 31 Dec 2026): what a branch lets them do, and what an order from a phone
//! may hold. The limits (20 dishes an order, 99 of each) are Proposed.

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use uuid::Uuid;

use super::restaurant_menu::check_option_ids;
use super::restaurant_modifier::check_modifier_ids;

/// The most lines one guest order holds (approved by Mwapsam 2 Jan 2027).
pub const MAX_LINES: usize = 20;
/// The most of one dish on a line (approved by Mwapsam 2 Jan 2027).
pub const MAX_QUANTITY: u32 = 99;
const NOTE_MAX_CHARS: usize = 140;
/// The most orders that wait for staff at one table, each from a phone they
/// haven't confirmed, so one table's never hide another's in the branch's list
/// (approved by Mwapsam 2 Jan 2027, review of PR 35).
pub const MAX_WAITING: i64 = 10;

/// Why a guest's order or a branch's setting is refused. The codes are part of
/// the API contract; never change one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum GuestRefusal {
    #[error("an order holds 1 to 20 dishes")]
    LinesInvalid,
    #[error("a quantity is 1 to 99")]
    QuantityInvalid,
    #[error("a note is at most 140 characters, with no control characters")]
    NoteInvalid,
    #[error("the order id must be a UUID v7 made within the last few minutes")]
    OrderIdInvalid,
    #[error("ordering needs the till that takes guests' orders, and only ordering has one")]
    TillRequired,
}

impl GuestRefusal {
    pub fn code(self) -> &'static str {
        match self {
            Self::LinesInvalid => "order_lines_invalid",
            Self::QuantityInvalid => "quantity_invalid",
            Self::NoteInvalid => "note_invalid",
            Self::OrderIdInvalid => "order_id_invalid",
            Self::TillRequired => "guest_till_required",
        }
    }
}

/// What guests in a branch can do with a table's code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuestSetting {
    Off,
    /// Read the menu.
    Menu,
    /// Read it and order, at this till.
    Order {
        till: Uuid,
    },
}

impl GuestSetting {
    /// `None` for an unknown mode; `TillRequired` when the till doesn't go
    /// with it.
    pub fn parse(mode: &str, till: Option<Uuid>) -> Option<Result<Self, GuestRefusal>> {
        Some(match (mode, till) {
            ("off", None) => Ok(Self::Off),
            ("menu", None) => Ok(Self::Menu),
            ("order", Some(till)) => Ok(Self::Order { till }),
            ("off" | "menu" | "order", _) => Err(GuestRefusal::TillRequired),
            _ => return None,
        })
    }

    pub fn mode(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Menu => "menu",
            Self::Order { .. } => "order",
        }
    }

    pub fn till(self) -> Option<Uuid> {
        match self {
            Self::Order { till } => Some(till),
            Self::Off | Self::Menu => None,
        }
    }
}

/// A new table code: 128 random bits, as 22 characters.
pub fn new_table_code() -> String {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).expect("the operating system's random source");
    URL_SAFE_NO_PAD.encode(bytes)
}

/// One dish a guest sends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GuestLine {
    pub product: Uuid,
    pub quantity: u32,
    pub modifiers: Vec<Uuid>,
    pub options: Vec<Uuid>,
    pub note: Option<String>,
}

impl GuestLine {
    /// The line with its note trimmed, a blank one left out.
    fn checked(self) -> Result<Self, &'static str> {
        if !(1..=MAX_QUANTITY).contains(&self.quantity) {
            return Err(GuestRefusal::QuantityInvalid.code());
        }
        check_modifier_ids(&self.modifiers).map_err(|refusal| refusal.code())?;
        check_option_ids(&self.options).map_err(|refusal| refusal.code())?;
        let note = self
            .note
            .map(|note| note.trim().to_owned())
            .filter(|note| !note.is_empty());
        if note.as_ref().is_some_and(|note| {
            note.chars().count() > NOTE_MAX_CHARS || note.chars().any(char::is_control)
        }) {
            return Err(GuestRefusal::NoteInvalid.code());
        }
        Ok(Self { note, ..self })
    }

    fn canonical(&self) -> String {
        let ids = |ids: &[Uuid]| {
            ids.iter()
                .map(Uuid::to_string)
                .collect::<Vec<_>>()
                .join(",")
        };
        format!(
            "{}|{}|{}|{}|{}",
            self.product,
            self.quantity,
            ids(&self.modifiers),
            ids(&self.options),
            self.note.as_deref().unwrap_or_default(),
        )
    }
}

/// A whole order's lines, checked before anything is stored; the error is
/// the refusal code.
pub fn check_lines(lines: Vec<GuestLine>) -> Result<Vec<GuestLine>, &'static str> {
    if !(1..=MAX_LINES).contains(&lines.len()) {
        return Err(GuestRefusal::LinesInvalid.code());
    }
    lines.into_iter().map(GuestLine::checked).collect()
}

/// The lines as one text, for the request's fingerprint. A note has no line
/// break, so lines never run together.
pub fn canonical(lines: &[GuestLine]) -> String {
    lines
        .iter()
        .map(GuestLine::canonical)
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(quantity: u32, note: Option<&str>) -> GuestLine {
        GuestLine {
            product: Uuid::from_u128(1),
            quantity,
            modifiers: vec![],
            options: vec![],
            note: note.map(str::to_owned),
        }
    }

    #[test]
    fn v32_an_order_holds_1_to_20_lines_of_1_to_99() {
        assert_eq!(check_lines(vec![]), Err("order_lines_invalid"));
        assert!(check_lines(vec![line(1, None); 20]).is_ok());
        assert_eq!(
            check_lines(vec![line(1, None); 21]),
            Err("order_lines_invalid")
        );
        assert!(check_lines(vec![line(99, None)]).is_ok());
        for quantity in [0, 100] {
            assert_eq!(
                check_lines(vec![line(quantity, None)]),
                Err("quantity_invalid")
            );
        }
        let twice = GuestLine {
            options: vec![Uuid::from_u128(2); 2],
            ..line(1, None)
        };
        assert_eq!(check_lines(vec![twice]), Err("answer_repeated"));
    }

    #[test]
    fn v32_a_note_is_short_plain_and_trimmed() {
        let note = |raw: &str| check_lines(vec![line(1, Some(raw))]).map(|l| l[0].note.clone());
        assert_eq!(note("  No onions "), Ok(Some("No onions".into())));
        assert_eq!(note("  "), Ok(None));
        assert!(note(&"é".repeat(140)).is_ok());
        for bad in ["a".repeat(141), "a\nb".into()] {
            assert_eq!(note(&bad), Err("note_invalid"));
        }
    }

    #[test]
    fn v32_a_table_code_is_22_characters_and_never_the_same() {
        let (one, other) = (new_table_code(), new_table_code());
        assert_eq!(one.len(), 22);
        assert!(one.parse::<scanpay_tx::TableCode>().is_ok());
        assert_ne!(one, other);
    }

    #[test]
    fn v32_ordering_names_its_till_and_nothing_else_does() {
        let till = Uuid::from_u128(7);
        let setting = GuestSetting::parse("order", Some(till)).unwrap().unwrap();
        assert_eq!((setting.mode(), setting.till()), ("order", Some(till)));
        assert_eq!(
            GuestSetting::parse("off", None),
            Some(Ok(GuestSetting::Off))
        );
        for (mode, till) in [("order", None), ("menu", Some(till)), ("off", Some(till))] {
            assert_eq!(
                GuestSetting::parse(mode, till),
                Some(Err(GuestRefusal::TillRequired))
            );
        }
        assert_eq!(GuestSetting::parse("pay", None), None);
    }
}
