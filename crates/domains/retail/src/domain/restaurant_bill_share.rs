//! Shares of a Restaurant bill (04 §8.4; V32, M2, decided by Mwapsam 31 Dec
//! 2026): what one person pays of a bill several people split. By dishes
//! (whole units, or one unit shared by several), equally, or all that is
//! owed. Every amount is worked out here from what the bill still owes; the
//! client names no money.

use std::collections::HashSet;

use scanpay_types::Money;
use uuid::Uuid;

use super::restaurant_bill::{
    BillBalance, BillRefusal, BillStatus, check_part_tender, settle_bill_tender,
};
use super::sale::{Settlement, TenderIntent};

/// The most live (held or paid) shares of one bill, which is also the most
/// people in an equal split or sharing one dish.
pub const MAX_SHARES: i64 = 50;
/// The most units one share names, so a request stays small.
const MAX_ITEMS: usize = 50;
/// How long a share is held before another may take what it is for
/// (Mwapsam, 1 Jan 2027).
pub const HOLD_MINUTES: i32 = 10;

/// One unit of a line (`2 x bream` is units 1 and 2), and how many people
/// share it; one means all that is left of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShareItem {
    pub line_no: i16,
    pub unit_no: i32,
    pub shared_by: i16,
}

/// What a person asks to pay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShareRequest {
    Items(Vec<ShareItem>),
    /// A new equal split, of what is owed now, between this many people.
    Equal(i16),
    /// Another share of the equal split that share belongs to.
    Join(Uuid),
    All,
}

impl ShareRequest {
    /// What is wrong with the request whatever the bill holds.
    pub fn check(&self) -> Result<(), BillRefusal> {
        let people = 1..=MAX_SHARES as i16;
        match self {
            Self::Items(items) => {
                let mut seen = HashSet::new();
                let fine = (1..=MAX_ITEMS).contains(&items.len())
                    && items.iter().all(|item| {
                        item.line_no > 0
                            && item.unit_no > 0
                            && people.contains(&item.shared_by)
                            && seen.insert((item.line_no, item.unit_no))
                    });
                if fine {
                    Ok(())
                } else {
                    Err(BillRefusal::ShareItemsInvalid)
                }
            }
            Self::Equal(count) if *count < 2 || !people.contains(count) => {
                Err(BillRefusal::SharePeopleInvalid)
            }
            Self::Equal(_) | Self::Join(_) | Self::All => Ok(()),
        }
    }

    /// The request as its command fingerprint takes it.
    pub fn canonical(&self) -> String {
        match self {
            Self::Items(items) => {
                let items: Vec<String> = items
                    .iter()
                    .map(|i| format!("{}.{}/{}", i.line_no, i.unit_no, i.shared_by))
                    .collect();
                format!("items|{}", items.join(","))
            }
            Self::Equal(people) => format!("equal|{people}"),
            Self::Join(share) => format!("join|{share}"),
            Self::All => "all".to_owned(),
        }
    }
}

/// One person's part of `of` split between `people`, when `left` of it is
/// not taken yet: rounded down to the ngwee, and whoever would leave only
/// the remainder (or less) takes all that is left. So the parts always add
/// up to `of`. No part may be under 1 ngwee (`split_too_small`).
pub fn one_part(of: Money, people: i16, left: Money) -> Result<Money, BillRefusal> {
    let (of_minor, count) = (of.amount_minor(), i64::from(people));
    let each = of_minor / count;
    if each < 1 {
        return Err(BillRefusal::SplitTooSmall);
    }
    if left.amount_minor() - each <= of_minor % count {
        return Ok(left);
    }
    Ok(Money::new(each, of.currency()))
}

/// Whether one more share of `amount` fits: not past what is owed, and the
/// last one allowed takes everything, or the rest could never be paid.
pub fn check_room(amount: Money, owed: Money, live: i64) -> Result<(), BillRefusal> {
    if amount.amount_minor() > owed.amount_minor() {
        return Err(BillRefusal::AmountExceedsRemaining);
    }
    if live >= MAX_SHARES || (live == MAX_SHARES - 1 && amount != owed) {
        return Err(BillRefusal::TooManyShares);
    }
    Ok(())
}

/// Whether an equal split between `people` can start on a bill with `live`
/// shares: everyone in it needs a share, or the last ones would be refused
/// after others had paid.
pub fn check_seats(people: i16, live: i64) -> Result<(), BillRefusal> {
    if live + i64::from(people) > MAX_SHARES {
        return Err(BillRefusal::TooManyShares);
    }
    Ok(())
}

/// Settles the one payment of a held share of an open bill, by a tender's
/// rules with the share as the whole: exactly its amount (`total_mismatch`),
/// and by card or mobile money unless it is the whole bill
/// (`split_tender_not_allowed`).
pub fn settle_share(
    bill_total: Money,
    share: Money,
    intent: TenderIntent,
    split_enabled: bool,
) -> Result<Settlement, BillRefusal> {
    check_part_tender(share, bill_total, &intent.kind)?;
    let balance = BillBalance {
        status: BillStatus::Open,
        total: share,
        applied: Money::new(0, share.currency()),
        tenders: 0,
    };
    let settlement = settle_bill_tender(balance, intent, split_enabled)?;
    if !settlement.completes {
        return Err(BillRefusal::TotalMismatch);
    }
    Ok(settlement)
}

#[cfg(test)]
mod tests {
    use scanpay_types::Currency;

    use super::*;

    fn k(minor: i64) -> Money {
        Money::new(minor, Currency::Zmw)
    }

    /// Everyone's part in turn, until nothing is left.
    fn parts(of: i64, people: i16) -> Vec<i64> {
        let mut left = of;
        let mut parts = Vec::new();
        while left > 0 {
            let part = one_part(k(of), people, k(left)).unwrap().amount_minor();
            parts.push(part);
            left -= part;
        }
        parts
    }

    #[test]
    fn awkward_totals_split_exactly_between_exactly_that_many() {
        assert_eq!(parts(10_000, 3), [3_333, 3_333, 3_334]);
        assert_eq!(parts(5_000, 3), [1_666, 1_666, 1_668]);
        for of in [50, 51, 99, 101, 9_999, 10_001, 123_457] {
            for people in 2..=50 {
                let parts = parts(of, people);
                assert_eq!(parts.len(), people as usize, "{of} by {people}");
                assert_eq!(parts.iter().sum::<i64>(), of, "{of} by {people}");
            }
        }
    }

    #[test]
    fn one_person_takes_all_that_is_left_and_no_part_is_nothing() {
        assert_eq!(one_part(k(5_000), 1, k(3_334)), Ok(k(3_334)));
        assert_eq!(
            one_part(k(5_000), 3, k(900)),
            Ok(k(900)),
            "less than a third is left"
        );
        assert_eq!(one_part(k(2), 3, k(2)), Err(BillRefusal::SplitTooSmall));
    }

    #[test]
    fn the_last_share_allowed_takes_everything() {
        assert_eq!(check_room(k(10), k(100), 48), Ok(()));
        assert_eq!(
            check_room(k(10), k(100), 49),
            Err(BillRefusal::TooManyShares)
        );
        assert_eq!(check_room(k(100), k(100), 49), Ok(()));
        assert_eq!(
            check_room(k(100), k(100), 50),
            Err(BillRefusal::TooManyShares)
        );
        assert_eq!(
            check_room(k(101), k(100), 0),
            Err(BillRefusal::AmountExceedsRemaining)
        );
    }

    #[test]
    fn an_equal_split_needs_room_for_everyone_in_it() {
        assert_eq!(check_seats(50, 0), Ok(()));
        assert_eq!(check_seats(49, 1), Ok(()));
        assert_eq!(check_seats(50, 1), Err(BillRefusal::TooManyShares));
    }

    #[test]
    fn each_request_has_its_own_fingerprint() {
        let item = |shared_by| ShareItem {
            line_no: 1,
            unit_no: 2,
            shared_by,
        };
        let asked = [
            ShareRequest::Items(vec![item(1)]),
            ShareRequest::Items(vec![item(2)]),
            ShareRequest::Equal(2),
            ShareRequest::Equal(3),
            ShareRequest::Join(Uuid::nil()),
            ShareRequest::All,
        ];
        let texts: HashSet<String> = asked.iter().map(ShareRequest::canonical).collect();
        assert_eq!(texts.len(), asked.len());
        assert_eq!(asked[1].canonical(), "items|1.2/2");
    }
}
