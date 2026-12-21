//! Report periods (Phase 2; POS-17): pure rules. A report covers whole
//! calendar days in Africa/Lusaka, both ends included, at most
//! [`MAX_DAYS`]. Which day a sale, return or refund counts on is decided
//! where the totals are written (`db::report`).

/// The longest period one report covers (Proposed): a leap year.
pub const MAX_DAYS: i64 = 366;

/// The days a report covers, both included.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReportPeriod {
    from: Day,
    to: Day,
}

/// A calendar day that exists, from 2000 to 9999.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Day {
    year: i64,
    month: i64,
    day: i64,
}

impl ReportPeriod {
    /// `None` unless both are real days written `YYYY-MM-DD`, `from` is not
    /// after `to`, and the period is at most [`MAX_DAYS`] long.
    pub fn parse(from: &str, to: &str) -> Option<Self> {
        let (from, to) = (Day::parse(from)?, Day::parse(to)?);
        (0..MAX_DAYS)
            .contains(&(to.number() - from.number()))
            .then_some(Self { from, to })
    }

    /// The first day, `YYYY-MM-DD`.
    pub fn from(&self) -> String {
        self.from.to_string()
    }

    /// The last day, `YYYY-MM-DD`.
    pub fn to(&self) -> String {
        self.to.to_string()
    }
}

impl Day {
    fn parse(text: &str) -> Option<Self> {
        let bytes = text.as_bytes();
        let shaped = bytes.len() == 10
            && bytes.iter().enumerate().all(|(i, b)| match i {
                4 | 7 => *b == b'-',
                _ => b.is_ascii_digit(),
            });
        if !shaped {
            return None;
        }
        let number = |range: std::ops::Range<usize>| -> i64 {
            bytes[range]
                .iter()
                .fold(0, |n, b| n * 10 + i64::from(b - b'0'))
        };
        let (year, month, day) = (number(0..4), number(5..7), number(8..10));
        let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
        let days = match month {
            2 if leap => 29,
            2 => 28,
            4 | 6 | 9 | 11 => 30,
            1..=12 => 31,
            _ => return None,
        };
        (year >= 2000 && (1..=days).contains(&day)).then_some(Self { year, month, day })
    }

    /// Days since a fixed day, to measure a period. Counting the year from
    /// March puts the leap day last.
    fn number(self) -> i64 {
        let (year, month) = if self.month > 2 {
            (self.year, self.month - 3)
        } else {
            (self.year - 1, self.month + 9)
        };
        365 * year + year / 4 - year / 100 + year / 400 + (153 * month + 2) / 5 + self.day
    }
}

impl std::fmt::Display for Day {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:04}-{:02}-{:02}", self.year, self.month, self.day)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_period_is_two_real_days_in_order() {
        let period = ReportPeriod::parse("2026-12-01", "2026-12-31").unwrap();
        assert_eq!(
            (period.from(), period.to()),
            ("2026-12-01".into(), "2026-12-31".into())
        );
        assert!(
            ReportPeriod::parse("2026-12-20", "2026-12-20").is_some(),
            "one day"
        );
        assert!(
            ReportPeriod::parse("2026-12-21", "2026-12-20").is_none(),
            "reversed"
        );
        assert!(
            ReportPeriod::parse("2027-01-01", "2026-12-31").is_none(),
            "reversed"
        );
    }

    #[test]
    fn a_day_that_does_not_exist_or_is_written_another_way_is_refused() {
        for day in [
            "2026-02-29",
            "2100-02-29",
            "2026-04-31",
            "2026-00-10",
            "2026-13-01",
            "2026-12-00",
            "2026-12-32",
            "1999-12-31",
            "2026-1-01",
            "20261201",
            "2026/12/01",
            "2026-12-01T00",
            "+026-12-01",
            "2026-12- 1",
            "",
            "today",
            "२०२६-12-01",
        ] {
            assert!(ReportPeriod::parse(day, "9999-12-31").is_none(), "{day:?}");
            assert!(ReportPeriod::parse("2000-01-01", day).is_none(), "{day:?}");
            assert!(ReportPeriod::parse(day, day).is_none(), "{day:?}");
        }
        for day in ["2024-02-29", "2000-02-29", "2026-02-28", "9999-12-31"] {
            assert!(ReportPeriod::parse(day, day).is_some(), "{day}");
        }
    }

    #[test]
    fn a_period_is_at_most_366_days() {
        assert!(
            ReportPeriod::parse("2024-01-01", "2024-12-31").is_some(),
            "366 days"
        );
        assert!(
            ReportPeriod::parse("2025-01-01", "2026-01-01").is_some(),
            "366 days"
        );
        assert!(
            ReportPeriod::parse("2025-01-01", "2026-01-02").is_none(),
            "367 days"
        );
        assert!(
            ReportPeriod::parse("2024-01-01", "2025-01-01").is_none(),
            "367 days"
        );
        assert!(
            ReportPeriod::parse("2023-03-01", "2024-02-29").is_some(),
            "366 days"
        );
        assert!(
            ReportPeriod::parse("2023-02-28", "2024-02-29").is_none(),
            "367 days"
        );
    }
}
