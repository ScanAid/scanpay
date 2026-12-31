//! The product catalogue (04 §8.4; POS-10): validated `create_product` and
//! `update_product` requests. The table's CHECKs say the same.
//!
//! Decided 18 Dec 2026 (Mwapsam): a price is 1 to 100,000,000 ngwee (K0.01
//! to K1,000,000); SKU and barcode are optional and unique per organization.
//! Proposed (05 §2): a name is 1 to 120 characters; a SKU is 1 to 64 letters,
//! digits, `.`, `_` or `-`, upper-cased; a barcode is 1 to 64 letters or
//! digits, kept as sent.

use scanpay_types::Currency;
use serde::Serialize;

use super::tax::parse_instant;

/// The lowest and highest unit price, in ngwee.
pub const PRICE_MIN: i64 = 1;
pub const PRICE_MAX: i64 = 100_000_000;
const NAME_MAX_CHARS: usize = 120;
const CODE_MAX_CHARS: usize = 64;
/// Proposed: as a customer search.
const SEARCH_MAX_CHARS: usize = 80;

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ProductError {
    #[error("a product name is required")]
    NameRequired,
    #[error("the product name is longer than 120 characters")]
    NameTooLong,
    #[error("the product name contains a control character")]
    ControlCharacter,
    #[error("a unit price is 1 to 100000000 ngwee (K0.01 to K1,000,000)")]
    PriceInvalid,
    #[error("the currency is not supported")]
    Currency,
    #[error("a SKU is 1 to 64 letters, digits, '.', '_' or '-'")]
    SkuInvalid,
    #[error("a barcode is 1 to 64 letters or digits")]
    BarcodeInvalid,
    #[error("the version is a positive whole number")]
    VersionInvalid,
    #[error("send at least one field to change")]
    NothingToChange,
    #[error("a search is at most 80 characters, with no control character")]
    SearchInvalid,
    #[error("changed_since is an `as_of` this list returned, with no other filter")]
    ChangedSinceInvalid,
}

impl ProductError {
    /// The API refusal code (400), stable for clients.
    pub fn code(self) -> &'static str {
        match self {
            Self::NameRequired => "product_name_required",
            Self::NameTooLong => "product_name_too_long",
            Self::ControlCharacter => "name_has_control_character",
            Self::PriceInvalid => "price_invalid",
            Self::Currency => "unsupported_currency",
            Self::SkuInvalid => "sku_invalid",
            Self::BarcodeInvalid => "barcode_invalid",
            Self::VersionInvalid => "version_invalid",
            Self::NothingToChange => "nothing_to_change",
            Self::SearchInvalid => "search_invalid",
            Self::ChangedSinceInvalid => "changed_since_invalid",
        }
    }
}

fn name(raw: &str) -> Result<String, ProductError> {
    let name = raw.trim();
    if name.chars().any(char::is_control) {
        return Err(ProductError::ControlCharacter);
    }
    if name.is_empty() {
        return Err(ProductError::NameRequired);
    }
    if name.chars().count() > NAME_MAX_CHARS {
        return Err(ProductError::NameTooLong);
    }
    Ok(name.to_owned())
}

fn price(minor: i64) -> Result<i64, ProductError> {
    if (PRICE_MIN..=PRICE_MAX).contains(&minor) {
        Ok(minor)
    } else {
        Err(ProductError::PriceInvalid)
    }
}

/// Trimmed and upper-cased, so `ab` and `AB` are one SKU.
fn sku(raw: &str) -> Result<String, ProductError> {
    let sku = raw.trim().to_ascii_uppercase();
    let valid = (1..=CODE_MAX_CHARS).contains(&sku.len())
        && sku
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || matches!(c, '.' | '_' | '-'));
    if valid {
        Ok(sku)
    } else {
        Err(ProductError::SkuInvalid)
    }
}

/// Trimmed and otherwise kept as scanned.
/// A barcode as scanned: trimmed, 1 to 64 letters and digits. Also what a
/// lookup by barcode accepts (POS-13).
pub fn barcode(raw: &str) -> Result<String, ProductError> {
    let barcode = raw.trim();
    let valid = (1..=CODE_MAX_CHARS).contains(&barcode.len())
        && barcode.chars().all(|c| c.is_ascii_alphanumeric());
    if valid {
        Ok(barcode.to_owned())
    } else {
        Err(ProductError::BarcodeInvalid)
    }
}

/// Trimmed; a blank search is none.
fn search(raw: &str) -> Result<Option<String>, ProductError> {
    let search = raw.trim();
    if search.chars().count() > SEARCH_MAX_CHARS || search.chars().any(char::is_control) {
        return Err(ProductError::SearchInvalid);
    }
    Ok((!search.is_empty()).then(|| search.to_owned()))
}

/// A validated `create_product` request. A new product is active.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NewProduct {
    name: String,
    unit_price_minor: i64,
    currency: Currency,
    sku: Option<String>,
    barcode: Option<String>,
}

impl NewProduct {
    pub fn parse(
        name: &str,
        unit_price_minor: i64,
        currency: &str,
        sku: Option<&str>,
        barcode: Option<&str>,
    ) -> Result<Self, ProductError> {
        Ok(Self {
            name: self::name(name)?,
            unit_price_minor: price(unit_price_minor)?,
            currency: currency.parse().map_err(|_| ProductError::Currency)?,
            sku: sku.map(self::sku).transpose()?,
            barcode: barcode.map(self::barcode).transpose()?,
        })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn unit_price_minor(&self) -> i64 {
        self.unit_price_minor
    }

    pub fn currency(&self) -> Currency {
        self.currency
    }

    pub fn sku(&self) -> Option<&str> {
        self.sku.as_deref()
    }

    pub fn barcode(&self) -> Option<&str> {
        self.barcode.as_deref()
    }

    /// The request in canonical form, for its fingerprint (05 TX-7):
    /// version 1 is this struct as JSON, fields in declaration order.
    pub fn canonical(&self) -> Vec<u8> {
        serde_json::to_vec(self).expect("strings and numbers always serialize")
    }
}

/// Which products a list returns; the default is all of them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProductFilter {
    active_only: bool,
    barcode: Option<String>,
    search: Option<String>,
    changed_since: Option<String>,
}

impl ProductFilter {
    /// `search`: any part of a name or SKU, any case, or the start of a
    /// barcode; a blank one is no search. `changed_since`: an instant the
    /// list itself returned. It stands alone, because a caller that also
    /// asked for active products only would never hear that one was stopped.
    pub fn parse(
        active_only: bool,
        barcode: Option<&str>,
        search: Option<&str>,
        changed_since: Option<&str>,
    ) -> Result<Self, ProductError> {
        let barcode = barcode.map(self::barcode).transpose()?;
        let search = search.map(self::search).transpose()?.flatten();
        if let Some(instant) = changed_since {
            parse_instant(instant).map_err(|_| ProductError::ChangedSinceInvalid)?;
            if active_only || barcode.is_some() || search.is_some() {
                return Err(ProductError::ChangedSinceInvalid);
            }
        }
        Ok(Self {
            active_only,
            barcode,
            search,
            changed_since: changed_since.map(str::to_owned),
        })
    }

    pub fn active_only(&self) -> bool {
        self.active_only
    }

    pub fn barcode(&self) -> Option<&str> {
        self.barcode.as_deref()
    }

    pub fn search(&self) -> Option<&str> {
        self.search.as_deref()
    }

    pub fn changed_since(&self) -> Option<&str> {
        self.changed_since.as_deref()
    }
}

/// The fields `update_product` may change, as they are or will be.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProductFields {
    pub name: String,
    pub unit_price_minor: i64,
    pub sku: Option<String>,
    pub barcode: Option<String>,
    pub active: bool,
}

/// A validated `update_product` request: the version the caller last read,
/// and each field to change. A field left out keeps its value; a SKU or
/// barcode sent as `null` is cleared.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ProductChange {
    version: i32,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    unit_price_minor: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sku: Option<Option<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    barcode: Option<Option<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    active: Option<bool>,
}

impl ProductChange {
    pub fn parse(
        version: i64,
        name: Option<&str>,
        unit_price_minor: Option<i64>,
        sku: Option<Option<&str>>,
        barcode: Option<Option<&str>>,
        active: Option<bool>,
    ) -> Result<Self, ProductError> {
        let version = i32::try_from(version)
            .ok()
            .filter(|v| *v > 0)
            .ok_or(ProductError::VersionInvalid)?;
        if name.is_none()
            && unit_price_minor.is_none()
            && sku.is_none()
            && barcode.is_none()
            && active.is_none()
        {
            return Err(ProductError::NothingToChange);
        }
        Ok(Self {
            version,
            name: name.map(self::name).transpose()?,
            unit_price_minor: unit_price_minor.map(price).transpose()?,
            sku: sku.map(|s| s.map(self::sku).transpose()).transpose()?,
            barcode: barcode
                .map(|b| b.map(self::barcode).transpose())
                .transpose()?,
            active,
        })
    }

    pub fn version(&self) -> i32 {
        self.version
    }

    /// `current` with this change applied.
    pub fn apply(&self, current: &ProductFields) -> ProductFields {
        ProductFields {
            name: self.name.clone().unwrap_or_else(|| current.name.clone()),
            unit_price_minor: self.unit_price_minor.unwrap_or(current.unit_price_minor),
            sku: self.sku.clone().unwrap_or_else(|| current.sku.clone()),
            barcode: self
                .barcode
                .clone()
                .unwrap_or_else(|| current.barcode.clone()),
            active: self.active.unwrap_or(current.active),
        }
    }

    /// The request in canonical form, for its fingerprint (05 TX-7):
    /// version 1 is this struct as JSON, fields in declaration order, a
    /// field left out omitted and a cleared one `null`.
    pub fn canonical(&self) -> Vec<u8> {
        serde_json::to_vec(self).expect("strings and numbers always serialize")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn soda() -> Result<NewProduct, ProductError> {
        NewProduct::parse("Soda 500ml", 1_500, "ZMW", None, None)
    }

    #[test]
    fn pos10_a_product_has_a_name_a_price_and_optional_codes() {
        let p = NewProduct::parse(
            "  Soda 500ml ",
            1_500,
            "ZMW",
            Some(" soda-500 "),
            Some(" 6001234567890 "),
        )
        .unwrap();
        assert_eq!(p.name(), "Soda 500ml");
        assert_eq!(p.unit_price_minor(), 1_500);
        assert_eq!(p.currency(), Currency::Zmw);
        assert_eq!(p.sku(), Some("SODA-500"));
        assert_eq!(p.barcode(), Some("6001234567890"));
        assert_eq!(
            (soda().unwrap().sku(), soda().unwrap().barcode()),
            (None, None)
        );
    }

    #[test]
    fn pos10_a_search_is_trimmed_short_and_printable_and_a_blank_one_is_none() {
        let search = |q: &str| ProductFilter::parse(false, None, Some(q), None);
        assert_eq!(search("  soap ").unwrap().search(), Some("soap"));
        assert_eq!(search("  ").unwrap(), ProductFilter::default());
        assert!(search(&"é".repeat(80)).is_ok());
        for bad in ["x".repeat(81), "a\u{7}b".to_owned()] {
            assert_eq!(search(&bad), Err(ProductError::SearchInvalid), "{bad:?}");
        }
    }

    #[test]
    fn pos10_changed_since_is_an_instant_and_stands_alone() {
        let at = "2026-12-31T08:00:00Z";
        let filter = ProductFilter::parse(false, None, None, Some(at)).unwrap();
        assert_eq!(filter.changed_since(), Some(at));
        for (active, barcode, search, since) in [
            (false, None, None, ""),
            (false, None, None, "yesterday"),
            (false, None, None, "2026-02-30T08:00:00Z"),
            (true, None, None, at),
            (false, Some("6001"), None, at),
            (false, None, Some("soap"), at),
        ] {
            assert_eq!(
                ProductFilter::parse(active, barcode, search, Some(since)),
                Err(ProductError::ChangedSinceInvalid),
                "{active} {barcode:?} {search:?} {since:?}"
            );
        }
    }

    #[test]
    fn a_price_is_one_ngwee_to_one_million_kwacha() {
        for ok in [PRICE_MIN, PRICE_MAX] {
            assert!(NewProduct::parse("x", ok, "ZMW", None, None).is_ok());
        }
        for bad in [0, -1, PRICE_MAX + 1, i64::MIN, i64::MAX] {
            assert_eq!(
                NewProduct::parse("x", bad, "ZMW", None, None),
                Err(ProductError::PriceInvalid),
                "{bad}"
            );
        }
        assert_eq!(
            NewProduct::parse("x", 1, "USD", None, None),
            Err(ProductError::Currency)
        );
    }

    #[test]
    fn a_name_is_required_short_and_printable() {
        let parse = |name: &str| NewProduct::parse(name, 1, "ZMW", None, None);
        assert_eq!(parse("  "), Err(ProductError::NameRequired));
        assert_eq!(parse(&"x".repeat(121)), Err(ProductError::NameTooLong));
        assert!(parse(&"é".repeat(120)).is_ok());
        assert_eq!(parse("a\u{7}b"), Err(ProductError::ControlCharacter));
    }

    #[test]
    fn a_sku_and_a_barcode_are_checked() {
        let with = |sku: Option<&str>, barcode: Option<&str>| {
            NewProduct::parse("x", 1, "ZMW", sku, barcode)
        };
        assert!(with(Some(&"A".repeat(64)), Some(&"9".repeat(64))).is_ok());
        assert!(with(Some("a.b_c-1"), Some("AbC123")).is_ok());
        for bad in ["", " ", "A B", "A/B", "Ä1", &"A".repeat(65)] {
            assert_eq!(
                with(Some(bad), None),
                Err(ProductError::SkuInvalid),
                "{bad:?}"
            );
        }
        for bad in ["", " ", "600 123", "600-123", &"9".repeat(65)] {
            assert_eq!(
                with(None, Some(bad)),
                Err(ProductError::BarcodeInvalid),
                "{bad:?}"
            );
        }
        assert_eq!(
            with(Some("ab"), None).unwrap().sku(),
            with(Some("AB"), None).unwrap().sku(),
            "SKUs are upper-cased, so ab and AB are one SKU"
        );
        assert_ne!(
            with(None, Some("ab")).unwrap().barcode(),
            with(None, Some("AB")).unwrap().barcode(),
            "barcodes are kept as scanned"
        );
    }

    #[test]
    fn the_canonical_form_changes_with_every_field() {
        let base = soda().unwrap().canonical();
        for other in [
            NewProduct::parse("Soda 330ml", 1_500, "ZMW", None, None),
            NewProduct::parse("Soda 500ml", 1_501, "ZMW", None, None),
            NewProduct::parse("Soda 500ml", 1_500, "ZMW", Some("S"), None),
            NewProduct::parse("Soda 500ml", 1_500, "ZMW", None, Some("1")),
        ] {
            assert_ne!(other.unwrap().canonical(), base);
        }
    }

    fn current() -> ProductFields {
        ProductFields {
            name: "Soda 500ml".to_owned(),
            unit_price_minor: 1_500,
            sku: Some("SODA-500".to_owned()),
            barcode: Some("6001".to_owned()),
            active: true,
        }
    }

    #[test]
    fn a_change_keeps_what_it_leaves_out_and_clears_what_it_nulls() {
        let change =
            ProductChange::parse(3, None, Some(1_200), Some(None), None, Some(false)).unwrap();
        assert_eq!(change.version(), 3);
        assert_eq!(
            change.apply(&current()),
            ProductFields {
                unit_price_minor: 1_200,
                sku: None,
                active: false,
                ..current()
            }
        );
        let renamed = ProductChange::parse(
            1,
            Some(" Soda 330ml "),
            None,
            Some(Some("s-330")),
            None,
            None,
        )
        .unwrap();
        let after = renamed.apply(&current());
        assert_eq!(
            (after.name.as_str(), after.sku.as_deref()),
            ("Soda 330ml", Some("S-330"))
        );
    }

    #[test]
    fn a_change_is_validated_like_a_new_product_and_must_change_something() {
        let change =
            |name, price, sku, barcode| ProductChange::parse(1, name, price, sku, barcode, None);
        assert_eq!(
            change(Some(" "), None, None, None),
            Err(ProductError::NameRequired)
        );
        assert_eq!(
            change(None, Some(0), None, None),
            Err(ProductError::PriceInvalid)
        );
        assert_eq!(
            change(None, None, Some(Some("A B")), None),
            Err(ProductError::SkuInvalid)
        );
        assert_eq!(
            change(None, None, None, Some(Some(""))),
            Err(ProductError::BarcodeInvalid)
        );
        assert_eq!(
            ProductChange::parse(1, None, None, None, None, None),
            Err(ProductError::NothingToChange)
        );
        for bad in [0, -1, i64::from(i32::MAX) + 1] {
            assert_eq!(
                ProductChange::parse(bad, None, None, None, None, Some(true)),
                Err(ProductError::VersionInvalid),
                "{bad}"
            );
        }
    }

    #[test]
    fn a_change_left_out_and_a_change_to_null_fingerprint_differently() {
        let left_out = ProductChange::parse(1, None, None, None, None, Some(true)).unwrap();
        let cleared = ProductChange::parse(1, None, None, Some(None), None, Some(true)).unwrap();
        assert_ne!(left_out.canonical(), cleared.canonical());
        let other_version = ProductChange::parse(2, None, None, None, None, Some(true)).unwrap();
        assert_ne!(left_out.canonical(), other_version.canonical());
    }
}
