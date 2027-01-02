//! Pure domain logic for `shared`: types, state machines, policy rules. No I/O.

pub mod auth;
pub mod branch;
pub mod business_lookup;
pub mod cashier;
pub mod device;
pub mod outbox;
pub mod owner_action;
pub mod pin;
pub mod registration;
pub mod staff;
pub mod step_up;

use scanpay_types::Product;
use serde::{Serialize, Serializer};

/// The longest legal or trading name, in characters (04 §8.0.2; the table's
/// CHECK says the same).
const NAME_MAX_CHARS: usize = 200;

/// A validated `create_organization` request (04 §8.0.4).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NewOrganization {
    legal_name: String,
    trading_name: Option<String>,
    /// Left out of the canonical form for Retail, so a request stored before
    /// the product existed still replays (05 TX-7).
    #[serde(serialize_with = "product_name", skip_serializing_if = "is_retail")]
    product: Product,
}

fn product_name<S: Serializer>(product: &Product, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(product.as_str())
}

fn is_retail(product: &Product) -> bool {
    *product == Product::Retail
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum OrganizationError {
    #[error("a legal name is required")]
    LegalNameRequired,
    #[error("the legal name is longer than 200 characters")]
    LegalNameTooLong,
    #[error("the trading name is longer than 200 characters")]
    TradingNameTooLong,
    #[error("a name contains a control character")]
    ControlCharacter,
}

impl OrganizationError {
    /// The API refusal code (400), stable for clients.
    pub fn code(self) -> &'static str {
        match self {
            Self::LegalNameRequired => "legal_name_required",
            Self::LegalNameTooLong => "legal_name_too_long",
            Self::TradingNameTooLong => "trading_name_too_long",
            Self::ControlCharacter => "name_has_control_character",
        }
    }
}

impl NewOrganization {
    /// Trims both names; a blank trading name means none.
    pub fn parse(legal_name: &str, trading_name: Option<&str>) -> Result<Self, OrganizationError> {
        let legal_name = name(legal_name, OrganizationError::LegalNameTooLong)?
            .ok_or(OrganizationError::LegalNameRequired)?;
        let trading_name = match trading_name {
            Some(t) => name(t, OrganizationError::TradingNameTooLong)?,
            None => None,
        };
        Ok(Self {
            legal_name,
            trading_name,
            product: Product::Retail,
        })
    }

    /// The product the organization runs (POS-26). Retail unless set.
    pub fn with_product(mut self, product: Product) -> Self {
        self.product = product;
        self
    }

    pub fn product(&self) -> Product {
        self.product
    }

    pub fn legal_name(&self) -> &str {
        &self.legal_name
    }

    pub fn trading_name(&self) -> Option<&str> {
        self.trading_name.as_deref()
    }

    /// The request in canonical form, for its fingerprint (05 TX-7):
    /// version 1 is this struct as JSON, fields in declaration order.
    pub fn canonical(&self) -> Vec<u8> {
        serde_json::to_vec(self).expect("two strings always serialize")
    }
}

/// A trimmed name, `None` if blank.
fn name(raw: &str, too_long: OrganizationError) -> Result<Option<String>, OrganizationError> {
    let trimmed = raw.trim();
    if trimmed.chars().any(char::is_control) {
        return Err(OrganizationError::ControlCharacter);
    }
    if trimmed.chars().count() > NAME_MAX_CHARS {
        return Err(too_long);
    }
    Ok((!trimmed.is_empty()).then(|| trimmed.to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_name_error_has_a_stable_api_code() {
        let codes = [
            (OrganizationError::LegalNameRequired, "legal_name_required"),
            (OrganizationError::LegalNameTooLong, "legal_name_too_long"),
            (
                OrganizationError::TradingNameTooLong,
                "trading_name_too_long",
            ),
            (
                OrganizationError::ControlCharacter,
                "name_has_control_character",
            ),
        ];
        for (err, code) in codes {
            assert_eq!(err.code(), code);
        }
    }

    #[test]
    fn names_are_trimmed_and_an_empty_trading_name_is_none() {
        let org = NewOrganization::parse("  Kabwe Traders Ltd ", Some("   ")).unwrap();
        assert_eq!(org.legal_name(), "Kabwe Traders Ltd");
        assert_eq!(org.trading_name(), None);
    }

    #[test]
    fn a_legal_name_is_required_and_at_most_200_characters() {
        assert_eq!(
            NewOrganization::parse("   ", None),
            Err(OrganizationError::LegalNameRequired)
        );
        assert!(NewOrganization::parse(&"é".repeat(200), None).is_ok());
        assert_eq!(
            NewOrganization::parse(&"a".repeat(201), None),
            Err(OrganizationError::LegalNameTooLong)
        );
    }

    #[test]
    fn a_trading_name_is_at_most_200_characters() {
        assert_eq!(
            NewOrganization::parse("Kabwe Traders", Some(&"a".repeat(201))),
            Err(OrganizationError::TradingNameTooLong)
        );
    }

    #[test]
    fn control_characters_are_refused() {
        assert_eq!(
            NewOrganization::parse("Kabwe\nTraders", None),
            Err(OrganizationError::ControlCharacter)
        );
        assert_eq!(
            NewOrganization::parse("Kabwe", Some("Corner\u{7}")),
            Err(OrganizationError::ControlCharacter)
        );
    }

    #[test]
    fn the_canonical_form_ignores_surrounding_whitespace_and_tells_requests_apart() {
        let a = NewOrganization::parse("Kabwe Traders", None).unwrap();
        let b = NewOrganization::parse(" Kabwe Traders ", Some("")).unwrap();
        let c = NewOrganization::parse("Kabwe Traders", Some("Corner")).unwrap();
        assert_eq!(a.canonical(), b.canonical());
        assert_ne!(a.canonical(), c.canonical());
    }

    #[test]
    fn an_organization_runs_retail_unless_it_is_given_another_product() {
        let org = NewOrganization::parse("Kabwe Traders", None).unwrap();
        assert_eq!(org.product(), Product::Retail);
        let cafe = org.clone().with_product(Product::Restaurant);
        assert_eq!(cafe.product(), Product::Restaurant);
    }

    #[test]
    fn a_retail_request_keeps_its_original_canonical_form() {
        // Requests stored before the product existed must still replay.
        let org = NewOrganization::parse("Kabwe Traders", Some("Corner")).unwrap();
        assert_eq!(
            org.canonical(),
            br#"{"legal_name":"Kabwe Traders","trading_name":"Corner"}"#.to_vec()
        );
        let same = org.clone().with_product(Product::Retail);
        assert_eq!(org.canonical(), same.canonical());
    }

    #[test]
    fn the_product_tells_requests_apart() {
        let retail = NewOrganization::parse("Kabwe Traders", None).unwrap();
        let cafe = retail.clone().with_product(Product::Restaurant);
        let fuel = retail.clone().with_product(Product::Fuel);
        assert_ne!(retail.canonical(), cafe.canonical());
        assert_ne!(cafe.canonical(), fuel.canonical());
    }
}
