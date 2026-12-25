//! Sales tax (04 §8.4; V23, decided by Mwapsam 25 Dec 2026, half-up rounding
//! the same day). Prices already include tax. An organization has one
//! percentage rate at a time, held in basis points (1600 is 16.00%); a sale
//! keeps the rate in force when it was made and the tax part of its payable
//! amount, rounded half up. Scanpay supplies no rate.

/// The largest rate: 100.00%.
const MAX_BASIS_POINTS: u16 = 10_000;

/// A percentage rate in basis points, 0 to 10,000. Zero is a rate: the tax
/// part is zero.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TaxRate(u16);

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum TaxError {
    #[error("a rate is a percentage from 0 to 100 with at most two decimals")]
    RateInvalid,
    #[error("a start time is written like 2027-01-01T00:00:00Z")]
    EffectiveFromInvalid,
}

impl TaxError {
    /// The API refusal code (400), stable for clients.
    pub fn code(self) -> &'static str {
        match self {
            Self::RateInvalid => "rate_invalid",
            Self::EffectiveFromInvalid => "effective_from_invalid",
        }
    }
}

impl TaxRate {
    /// A rate from basis points, or `None` above 100.00%.
    pub fn from_basis_points(basis_points: u16) -> Option<Self> {
        (basis_points <= MAX_BASIS_POINTS).then_some(Self(basis_points))
    }

    /// Parses the text an Owner types, such as `16`, `16.5` or `7.25`: digits,
    /// optionally a point and one or two decimals, no sign, no exponent, no
    /// spaces, and not above 100. Floats are never involved.
    pub fn parse_percent(text: &str) -> Result<Self, TaxError> {
        let (whole, fraction) = match text.split_once('.') {
            Some((whole, fraction)) => (whole, fraction),
            None => (text, ""),
        };
        let digits = |part: &str| part.bytes().all(|b| b.is_ascii_digit());
        if whole.is_empty()
            || whole.len() > 3
            || !digits(whole)
            || fraction.len() > 2
            || !digits(fraction)
            || (text.contains('.') && fraction.is_empty())
        {
            return Err(TaxError::RateInvalid);
        }
        // Above 100 first, and the sum in a wider type: three digits can
        // reach 999, and 999 * 100 does not fit in 16 bits.
        let whole: u32 = whole.parse().map_err(|_| TaxError::RateInvalid)?;
        if whole > u32::from(MAX_BASIS_POINTS) / 100 {
            return Err(TaxError::RateInvalid);
        }
        let hundredths: u32 = match fraction.len() {
            0 => 0,
            1 => fraction.parse::<u32>().map_err(|_| TaxError::RateInvalid)? * 10,
            _ => fraction.parse().map_err(|_| TaxError::RateInvalid)?,
        };
        u16::try_from(whole * 100 + hundredths)
            .ok()
            .and_then(Self::from_basis_points)
            .ok_or(TaxError::RateInvalid)
    }

    pub fn basis_points(self) -> u16 {
        self.0
    }

    /// The rate as the API shows it: always two decimals, such as `16.00`.
    pub fn percent_text(self) -> String {
        format!("{}.{:02}", self.0 / 100, self.0 % 100)
    }
}

/// A payable amount split into its tax part and the rest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TaxSplit {
    pub tax_minor: i64,
    pub net_minor: i64,
}

/// The tax part of `payable_minor` (a price that includes tax), rounded half
/// up: `payable * rate / (1 + rate)`. The database checks the same formula on
/// every sale, in the same integer arithmetic.
pub fn split(payable_minor: i64, rate: TaxRate) -> TaxSplit {
    let bp = i64::from(rate.0);
    let divisor = 10_000 + bp;
    let tax_minor = (payable_minor * bp * 2 + divisor) / (2 * divisor);
    TaxSplit {
        tax_minor,
        net_minor: payable_minor - tax_minor,
    }
}

/// A start time written as `YYYY-MM-DDTHH:MM:SSZ` (UTC), year 2000 to 2100,
/// checked here so the database never parses what a client sent.
pub fn parse_instant(text: &str) -> Result<&str, TaxError> {
    let bytes = text.as_bytes();
    let shape = b"dddd-dd-ddTdd:dd:ddZ";
    if bytes.len() != shape.len()
        || !bytes.iter().zip(shape).all(|(b, s)| match s {
            b'd' => b.is_ascii_digit(),
            other => b == other,
        })
    {
        return Err(TaxError::EffectiveFromInvalid);
    }
    let number = |from: usize, to: usize| text[from..to].parse::<u32>().unwrap_or(u32::MAX);
    let (year, month, day) = (number(0, 4), number(5, 7), number(8, 10));
    let (hour, minute, second) = (number(11, 13), number(14, 16), number(17, 19));
    let leap = (year % 4 == 0 && year % 100 != 0) || year % 400 == 0;
    let days = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => return Err(TaxError::EffectiveFromInvalid),
    };
    if !(2000..=2100).contains(&year)
        || !(1..=days).contains(&day)
        || hour > 23
        || minute > 59
        || second > 59
    {
        return Err(TaxError::EffectiveFromInvalid);
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rate(text: &str) -> TaxRate {
        TaxRate::parse_percent(text).unwrap()
    }

    #[test]
    fn a_percentage_becomes_basis_points() {
        for (text, bp) in [
            ("0", 0),
            ("16", 1600),
            ("16.5", 1650),
            ("16.50", 1650),
            ("7.25", 725),
            ("0.01", 1),
            ("100", 10_000),
            ("100.00", 10_000),
            ("005", 500),
        ] {
            assert_eq!(rate(text).basis_points(), bp, "{text}");
        }
    }

    #[test]
    fn anything_else_is_not_a_rate() {
        for text in [
            "", ".", "16.", ".5", "-1", "+16", "16%", " 16", "16 ", "1e1", "16.123", "100.01",
            "101", "1000", "abc", "1,5", "16..5", "٣",
            // Three digits that a 16-bit sum would wrap into a small rate.
            "656", "670", "999", "655.36", "700.5",
        ] {
            assert_eq!(
                TaxRate::parse_percent(text),
                Err(TaxError::RateInvalid),
                "{text:?}"
            );
        }
    }

    #[test]
    fn a_rate_is_shown_with_two_decimals() {
        assert_eq!(rate("16").percent_text(), "16.00");
        assert_eq!(rate("7.5").percent_text(), "7.50");
        assert_eq!(rate("0").percent_text(), "0.00");
        assert_eq!(rate("100").percent_text(), "100.00");
        assert_eq!(rate("0.01").percent_text(), "0.01");
    }

    #[test]
    fn the_tax_part_of_a_price_that_includes_it_is_rounded_half_up() {
        // K100.00 at 16%: 10000 * 1600 / 11600 = 1379.31, so 1379 and 8621.
        assert_eq!(
            split(10_000, rate("16")),
            TaxSplit {
                tax_minor: 1379,
                net_minor: 8621
            }
        );
        // K30.00 at 16%: 413.79 rounds up to 414.
        assert_eq!(split(3_000, rate("16")).tax_minor, 414);
        // Exactly one half goes up: 5 at 100% is 2.5, so 3.
        assert_eq!(split(5, rate("100")).tax_minor, 3);
        assert_eq!(split(1, rate("100")).tax_minor, 1);
        // Just under a half goes down: 1 at 49.99% is 0.3333.
        assert_eq!(split(1, rate("49.99")).tax_minor, 0);
        // A rate of zero has no tax part.
        assert_eq!(
            split(8_500, rate("0")),
            TaxSplit {
                tax_minor: 0,
                net_minor: 8_500
            }
        );
    }

    #[test]
    fn the_two_parts_always_add_up_to_what_was_paid() {
        for bp in [0u16, 1, 725, 1600, 1650, 9_999, 10_000] {
            let r = TaxRate::from_basis_points(bp).unwrap();
            for payable in [1i64, 2, 3, 99, 100, 1_234, 99_999, 1_000_000_000] {
                let s = split(payable, r);
                assert_eq!(s.tax_minor + s.net_minor, payable, "{bp} {payable}");
                assert!(s.tax_minor >= 0 && s.net_minor >= 0, "{bp} {payable}");
            }
        }
    }

    #[test]
    fn the_largest_sale_and_rate_do_not_overflow() {
        let s = split(1_000_000_000, rate("100"));
        assert_eq!(s.tax_minor, 500_000_000);
    }

    #[test]
    fn a_start_time_is_a_whole_utc_instant() {
        for ok in [
            "2027-01-01T00:00:00Z",
            "2028-02-29T23:59:59Z",
            "2000-01-01T00:00:00Z",
            "2100-12-31T23:59:59Z",
        ] {
            assert_eq!(parse_instant(ok), Ok(ok));
        }
        for bad in [
            "",
            "2027-01-01",
            "2027-01-01T00:00:00",
            "2027-01-01T00:00:00+02:00",
            "2027-01-01 00:00:00Z",
            "2027-13-01T00:00:00Z",
            "2027-02-29T00:00:00Z",
            "2027-04-31T00:00:00Z",
            "2027-01-00T00:00:00Z",
            "2027-01-01T24:00:00Z",
            "2027-01-01T00:60:00Z",
            "2027-01-01T00:00:60Z",
            "1999-12-31T23:59:59Z",
            "2101-01-01T00:00:00Z",
            "2027-01-01T00:00:00Z ",
            "２０２７-01-01T00:00:00Z",
        ] {
            assert_eq!(
                parse_instant(bad),
                Err(TaxError::EffectiveFromInvalid),
                "{bad:?}"
            );
        }
    }
}
