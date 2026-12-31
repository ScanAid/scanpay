//! The Restaurant menu (V33, decided 31 Dec 2026): what a menu adds to the
//! catalogue. A dish is a product; the menu says which group it is in, who
//! makes it (kitchen or bar) and which questions a waiter must ask. Each
//! question has 1 to 20 answers (options), each adding zero or more to a
//! unit; a dish asks at most 5; a line answers every one of them once.

use uuid::Uuid;

use super::restaurant_modifier::MAX_PRICE_CHANGE_MINOR;

const GROUP_NAME_MAX_CHARS: usize = 40;
const ITEM_NAME_MAX_CHARS: usize = 60;
/// The most questions a dish asks, so the most answers a line carries.
pub const MAX_CHOICES: usize = 5;
/// The most active options a question has.
pub const MAX_OPTIONS: usize = 20;
const MAX_GROUP_POSITION: i32 = 1_000;
const MAX_DISH_POSITION: i32 = 100_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum MenuRefusal {
    #[error("a name is needed")]
    NameRequired,
    #[error("a group's name is at most 40 characters, a question's or an option's 60")]
    NameTooLong,
    #[error("a name can't contain a control character")]
    NameHasControlCharacter,
    #[error("a price change is 0 to K100,000")]
    PriceChangeInvalid,
    #[error("a position is 1 to 1,000 for a group and 1 to 100,000 for a dish")]
    PositionInvalid,
    #[error("a change says what to change")]
    NothingToChange,
    #[error("a question needs at least one option")]
    OptionsRequired,
    #[error("a question has at most 20 options")]
    TooManyOptions,
    #[error("a question keeps at least one option")]
    LastOption,
    #[error("a dish asks at most 5 questions")]
    TooManyChoices,
    #[error("a dish asks each question once")]
    ChoiceRepeated,
    #[error("a line carries at most 5 answers")]
    TooManyAnswers,
    #[error("a line answers each question once")]
    AnswerRepeated,
    #[error("the dish doesn't offer that option")]
    OptionNotFound,
    #[error("the dish asks a question the line doesn't answer")]
    ChoiceRequired,
}

impl MenuRefusal {
    /// The API refusal code, stable for clients.
    pub fn code(self) -> &'static str {
        match self {
            Self::NameRequired => "name_required",
            Self::NameTooLong => "name_too_long",
            Self::NameHasControlCharacter => "name_has_control_character",
            Self::PriceChangeInvalid => "price_change_invalid",
            Self::PositionInvalid => "position_invalid",
            Self::NothingToChange => "nothing_to_change",
            Self::OptionsRequired => "options_required",
            Self::TooManyOptions => "too_many_options",
            Self::LastOption => "last_option",
            Self::TooManyChoices => "too_many_choices",
            Self::ChoiceRepeated => "choice_repeated",
            Self::TooManyAnswers => "too_many_answers",
            Self::AnswerRepeated => "answer_repeated",
            Self::OptionNotFound => "option_not_found",
            Self::ChoiceRequired => "choice_required",
        }
    }
}

/// A group's, question's or option's name: trimmed, no control characters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MenuName(String);

impl MenuName {
    /// A group's: 1 to 40 characters.
    pub fn group(raw: &str) -> Result<Self, MenuRefusal> {
        Self::parse(raw, GROUP_NAME_MAX_CHARS)
    }

    /// A question's or an option's: 1 to 60 characters.
    pub fn item(raw: &str) -> Result<Self, MenuRefusal> {
        Self::parse(raw, ITEM_NAME_MAX_CHARS)
    }

    fn parse(raw: &str, most: usize) -> Result<Self, MenuRefusal> {
        let trimmed = raw.trim();
        if trimmed.chars().any(char::is_control) {
            return Err(MenuRefusal::NameHasControlCharacter);
        }
        match trimmed.chars().count() {
            0 => Err(MenuRefusal::NameRequired),
            length if length > most => Err(MenuRefusal::NameTooLong),
            _ => Ok(Self(trimmed.to_owned())),
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// An option to add to a question: its name and what it adds to a unit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewOption {
    pub name: MenuName,
    pub price_change_minor: i64,
}

impl NewOption {
    pub fn new(name: &str, price_change_minor: i64) -> Result<Self, MenuRefusal> {
        if !(0..=MAX_PRICE_CHANGE_MINOR).contains(&price_change_minor) {
            return Err(MenuRefusal::PriceChangeInvalid);
        }
        Ok(Self {
            name: MenuName::item(name)?,
            price_change_minor,
        })
    }
}

/// A new question has 1 to 20 options.
pub fn check_new_options(options: &[NewOption]) -> Result<(), MenuRefusal> {
    match options.len() {
        0 => Err(MenuRefusal::OptionsRequired),
        1..=MAX_OPTIONS => Ok(()),
        _ => Err(MenuRefusal::TooManyOptions),
    }
}

/// Who makes a dish.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Station {
    Kitchen,
    Bar,
}

impl Station {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Kitchen => "kitchen",
            Self::Bar => "bar",
        }
    }
}

/// A group moves to position 1 to 1,000.
pub fn check_group_position(position: i32) -> Result<(), MenuRefusal> {
    in_range(position, MAX_GROUP_POSITION)
}

fn in_range(position: i32, most: i32) -> Result<(), MenuRefusal> {
    if (1..=most).contains(&position) {
        Ok(())
    } else {
        Err(MenuRefusal::PositionInvalid)
    }
}

/// Everything the menu says about a dish, replacing what it said.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DishSettings {
    /// The version being replaced: 0 for a dish the menu says nothing of yet.
    pub version: i32,
    /// `None` puts it under "Other".
    pub group: Option<Uuid>,
    pub station: Station,
    /// `None` keeps its position, or puts a new one last.
    pub position: Option<i32>,
    /// The questions it asks, in order.
    pub choices: Vec<Uuid>,
}

impl DishSettings {
    pub fn check(&self) -> Result<(), MenuRefusal> {
        if let Some(position) = self.position {
            in_range(position, MAX_DISH_POSITION)?;
        }
        if self.choices.len() > MAX_CHOICES {
            return Err(MenuRefusal::TooManyChoices);
        }
        if repeats(&self.choices) {
            return Err(MenuRefusal::ChoiceRepeated);
        }
        Ok(())
    }
}

fn repeats(ids: &[Uuid]) -> bool {
    let mut seen = ids.to_vec();
    seen.sort_unstable();
    seen.dedup();
    seen.len() != ids.len()
}

/// The options chosen for a line: at most 5, each once.
pub fn check_option_ids(ids: &[Uuid]) -> Result<(), MenuRefusal> {
    if ids.len() > MAX_CHOICES {
        return Err(MenuRefusal::TooManyAnswers);
    }
    if repeats(ids) {
        return Err(MenuRefusal::AnswerRepeated);
    }
    Ok(())
}

/// An option of a question, with the menu's words and price: one a dish
/// offers, or the answer a line carries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Answer {
    pub choice: Uuid,
    pub option: Uuid,
    pub choice_name: String,
    pub option_name: String,
    pub price_change_minor: i64,
}

/// The answers `chosen` gives to a dish's questions, in the dish's order.
/// `offered` is every active option of every question the dish asks, its
/// questions in order.
pub fn answer(offered: &[Answer], chosen: &[Uuid]) -> Result<Vec<Answer>, MenuRefusal> {
    if chosen
        .iter()
        .any(|id| !offered.iter().any(|o| o.option == *id))
    {
        return Err(MenuRefusal::OptionNotFound);
    }
    let answers: Vec<Answer> = offered
        .iter()
        .filter(|o| chosen.contains(&o.option))
        .cloned()
        .collect();
    let answering = |choice: Uuid| answers.iter().filter(|a| a.choice == choice).count();
    if answers.iter().any(|a| answering(a.choice) > 1) {
        return Err(MenuRefusal::AnswerRepeated);
    }
    if offered.iter().any(|o| answering(o.choice) == 0) {
        return Err(MenuRefusal::ChoiceRequired);
    }
    Ok(answers)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn offer(choice: u128, option: u128) -> Answer {
        Answer {
            choice: Uuid::from_u128(choice),
            option: Uuid::from_u128(option),
            choice_name: format!("Question {choice}"),
            option_name: format!("Option {option}"),
            price_change_minor: 0,
        }
    }

    fn ids(options: &[u128]) -> Vec<Uuid> {
        options.iter().copied().map(Uuid::from_u128).collect()
    }

    #[test]
    fn a_menu_name_is_trimmed_plain_and_within_its_length() {
        assert_eq!(MenuName::group("  Grill ").unwrap().as_str(), "Grill");
        assert_eq!(MenuName::group(" "), Err(MenuRefusal::NameRequired));
        assert_eq!(
            MenuName::item("How\ncooked?"),
            Err(MenuRefusal::NameHasControlCharacter)
        );
        assert!(MenuName::group(&"é".repeat(40)).is_ok());
        assert_eq!(
            MenuName::group(&"a".repeat(41)),
            Err(MenuRefusal::NameTooLong)
        );
        assert!(MenuName::item(&"a".repeat(60)).is_ok());
        assert_eq!(
            MenuName::item(&"a".repeat(61)),
            Err(MenuRefusal::NameTooLong)
        );
    }

    #[test]
    fn an_option_adds_zero_to_k100_000_and_a_question_has_1_to_20() {
        let option = NewOption::new("Large", 10_000_000).unwrap();
        for change in [-1, 10_000_001] {
            assert_eq!(
                NewOption::new("Large", change),
                Err(MenuRefusal::PriceChangeInvalid)
            );
        }
        assert_eq!(check_new_options(&[]), Err(MenuRefusal::OptionsRequired));
        assert_eq!(check_new_options(&vec![option.clone(); 20]), Ok(()));
        assert_eq!(
            check_new_options(&vec![option; 21]),
            Err(MenuRefusal::TooManyOptions)
        );
    }

    #[test]
    fn a_dish_asks_at_most_5_questions_each_once() {
        let settings = |choices: &[u128], position| DishSettings {
            version: 0,
            group: None,
            station: Station::Kitchen,
            position,
            choices: ids(choices),
        };
        assert_eq!(settings(&[1, 2, 3, 4, 5], Some(100_000)).check(), Ok(()));
        assert_eq!(
            settings(&[1, 2, 3, 4, 5, 6], None).check(),
            Err(MenuRefusal::TooManyChoices)
        );
        assert_eq!(
            settings(&[1, 1], None).check(),
            Err(MenuRefusal::ChoiceRepeated)
        );
        for position in [0, 100_001] {
            assert_eq!(
                settings(&[], Some(position)).check(),
                Err(MenuRefusal::PositionInvalid)
            );
        }
        assert_eq!(check_group_position(1_000), Ok(()));
        assert_eq!(
            check_group_position(1_001),
            Err(MenuRefusal::PositionInvalid)
        );
    }

    #[test]
    fn a_line_carries_at_most_5_options_each_once() {
        assert_eq!(check_option_ids(&ids(&[1, 2, 3, 4, 5])), Ok(()));
        assert_eq!(
            check_option_ids(&ids(&[1, 2, 3, 4, 5, 6])),
            Err(MenuRefusal::TooManyAnswers)
        );
        assert_eq!(
            check_option_ids(&ids(&[1, 1])),
            Err(MenuRefusal::AnswerRepeated)
        );
    }

    #[test]
    fn a_line_answers_every_question_once_in_the_dishs_order() {
        let offered = [offer(1, 11), offer(1, 12), offer(2, 21), offer(2, 22)];
        assert_eq!(
            answer(&offered, &ids(&[21, 12])),
            Ok(vec![offer(1, 12), offer(2, 21)])
        );
        assert_eq!(answer(&[], &[]), Ok(vec![]));
        assert_eq!(answer(&offered, &[]), Err(MenuRefusal::ChoiceRequired));
        assert_eq!(
            answer(&offered, &ids(&[21])),
            Err(MenuRefusal::ChoiceRequired)
        );
        assert_eq!(
            answer(&offered, &ids(&[11, 12, 21])),
            Err(MenuRefusal::AnswerRepeated)
        );
        assert_eq!(
            answer(&offered, &ids(&[11, 99])),
            Err(MenuRefusal::OptionNotFound)
        );
        assert_eq!(answer(&[], &ids(&[11])), Err(MenuRefusal::OptionNotFound));
    }
}
