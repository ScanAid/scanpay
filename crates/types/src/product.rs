use crate::ValidationError;

/// The product an organization runs (POS-26; V1 amended 17 Dec 2026). Each
/// organization runs exactly one, set at onboarding and fixed until V30
/// decides otherwise. The names are stable: they are stored and sent in the
/// API.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Product {
    Retail,
    Restaurant,
    Fuel,
    Transit,
}

impl Product {
    /// The stable name, as stored and sent.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Retail => "retail",
            Self::Restaurant => "restaurant",
            Self::Fuel => "fuel",
            Self::Transit => "transit",
        }
    }

    /// Exactly one of the four names: no case folding and no trimming.
    pub fn parse(raw: &str) -> Result<Self, ValidationError> {
        match raw {
            "retail" => Ok(Self::Retail),
            "restaurant" => Ok(Self::Restaurant),
            "fuel" => Ok(Self::Fuel),
            "transit" => Ok(Self::Transit),
            _ => Err(ValidationError::InvalidProduct),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_product_round_trips_through_its_stable_name() {
        for (product, name) in [
            (Product::Retail, "retail"),
            (Product::Restaurant, "restaurant"),
            (Product::Fuel, "fuel"),
            (Product::Transit, "transit"),
        ] {
            assert_eq!(product.as_str(), name);
            assert_eq!(Product::parse(name), Ok(product));
        }
    }

    #[test]
    fn a_product_name_is_exact() {
        for bad in ["", "Retail", " retail", "retail ", "bar", "RESTAURANT"] {
            assert_eq!(Product::parse(bad), Err(ValidationError::InvalidProduct));
        }
    }

    #[test]
    fn the_invalid_product_code_is_stable() {
        assert_eq!(ValidationError::InvalidProduct.code(), "invalid_product");
    }
}
