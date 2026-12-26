//! Offline sales (POS-21 to POS-23; V17 and V28, decided 25 Dec 2026): the
//! rules for a sale a device made without a connection and syncs later.
//! Pure logic, no I/O.

use uuid::Uuid;

/// How old an offline sale may be when it is synced: 72 hours (V17, decided
/// 25 Dec 2026). An older one waits for review instead.
pub const OFFLINE_MAX_AGE_MS: i64 = 72 * 60 * 60 * 1000;
/// How far ahead of the server's clock a sale's time may be (a device clock
/// a little fast).
pub const OFFLINE_MAX_AHEAD_MS: i64 = 2 * 60 * 1000;
/// How far a sale's id (UUID v7) may differ from its stated time: the
/// device makes the id when it makes the sale.
pub const OFFLINE_ID_SKEW_MS: i64 = 10 * 60 * 1000;

/// Why an offline sale or its provisional reference is refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OfflineRefusal {
    SaleIdInvalid,
    MadeAtInvalid,
    SaleTooOld,
    ProvisionalReferenceInvalid,
}

impl OfflineRefusal {
    pub fn code(self) -> &'static str {
        match self {
            Self::SaleIdInvalid => "sale_id_invalid",
            Self::MadeAtInvalid => "made_at_invalid",
            Self::SaleTooOld => "sale_too_old",
            Self::ProvisionalReferenceInvalid => "provisional_reference_invalid",
        }
    }
}

/// Checks an offline sale's id and the time the device says it was made, as
/// Unix milliseconds, against the server's clock `now_ms`.
pub fn check_offline_sale(id: Uuid, made_ms: i64, now_ms: i64) -> Result<(), OfflineRefusal> {
    if id.get_version_num() != 7 {
        return Err(OfflineRefusal::SaleIdInvalid);
    }
    if made_ms.saturating_sub(now_ms) > OFFLINE_MAX_AHEAD_MS {
        return Err(OfflineRefusal::MadeAtInvalid);
    }
    let id_ms = i64::try_from(id.as_u128() >> 80).map_err(|_| OfflineRefusal::SaleIdInvalid)?;
    if (id_ms - made_ms).abs() > OFFLINE_ID_SKEW_MS {
        return Err(OfflineRefusal::SaleIdInvalid);
    }
    if now_ms.saturating_sub(made_ms) > OFFLINE_MAX_AGE_MS {
        return Err(OfflineRefusal::SaleTooOld);
    }
    Ok(())
}

/// Checks a provisional reference, `P-<till code>-<device counter>` (V28):
/// the till's own code and one to nine digits.
pub fn check_provisional_reference(reference: &str, till_code: &str) -> Result<(), OfflineRefusal> {
    let counter = reference
        .strip_prefix("P-")
        .and_then(|rest| rest.strip_prefix(till_code))
        .and_then(|rest| rest.strip_prefix('-'));
    match counter {
        Some(c) if (1..=9).contains(&c.len()) && c.bytes().all(|b| b.is_ascii_digit()) => Ok(()),
        _ => Err(OfflineRefusal::ProvisionalReferenceInvalid),
    }
}

/// Whether text has the shape of a provisional reference, `P-<till code>-
/// <device counter>` (V28): for looking one up, where the till is not known.
pub fn is_provisional_reference(text: &str) -> bool {
    let Some(rest) = text.strip_prefix("P-") else {
        return false;
    };
    let Some((code, counter)) = rest.rsplit_once('-') else {
        return false;
    };
    (1..=8).contains(&code.len())
        && code
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
        && (1..=9).contains(&counter.len())
        && counter.bytes().all(|b| b.is_ascii_digit())
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_800_000_000_000;

    /// A UUID v7 made at `ms` Unix milliseconds.
    fn id_at(ms: i64) -> Uuid {
        let ts = u128::try_from(ms).unwrap();
        let bits = (ts << 80) | (0x7u128 << 76) | (0x2u128 << 62) | 0x1234_5678_9abc;
        Uuid::from_u128(bits)
    }

    #[test]
    fn a_sale_made_within_72_hours_is_accepted_and_the_limit_is_exact() {
        let made = NOW - OFFLINE_MAX_AGE_MS;
        assert_eq!(check_offline_sale(id_at(made), made, NOW), Ok(()));
        let older = made - 1;
        assert_eq!(
            check_offline_sale(id_at(older), older, NOW),
            Err(OfflineRefusal::SaleTooOld)
        );
    }

    #[test]
    fn a_sale_made_in_the_future_is_refused_beyond_a_little_clock_drift() {
        let made = NOW + OFFLINE_MAX_AHEAD_MS;
        assert_eq!(check_offline_sale(id_at(made), made, NOW), Ok(()));
        let ahead = made + 1;
        assert_eq!(
            check_offline_sale(id_at(ahead), ahead, NOW),
            Err(OfflineRefusal::MadeAtInvalid)
        );
    }

    #[test]
    fn the_id_must_be_a_v7_made_when_the_sale_was() {
        let made = NOW - 3_600_000;
        assert_eq!(
            check_offline_sale(Uuid::nil(), made, NOW),
            Err(OfflineRefusal::SaleIdInvalid)
        );
        assert_eq!(
            check_offline_sale(Uuid::from_u128(1 << 76 | 4 << 76), made, NOW),
            Err(OfflineRefusal::SaleIdInvalid)
        );
        assert_eq!(
            check_offline_sale(id_at(made + OFFLINE_ID_SKEW_MS), made, NOW),
            Ok(())
        );
        assert_eq!(
            check_offline_sale(id_at(made + OFFLINE_ID_SKEW_MS + 1), made, NOW),
            Err(OfflineRefusal::SaleIdInvalid)
        );
        assert_eq!(
            check_offline_sale(id_at(made - OFFLINE_ID_SKEW_MS - 1), made, NOW),
            Err(OfflineRefusal::SaleIdInvalid)
        );
    }

    #[test]
    fn a_provisional_reference_is_p_the_tills_code_and_a_device_counter() {
        for good in ["P-T03-000017", "P-T03-1", "P-T03-123456789"] {
            assert_eq!(check_provisional_reference(good, "T03"), Ok(()), "{good}");
        }
        for bad in [
            "P-T03-",
            "P-T03-1234567890",
            "P-T04-000017",
            "p-T03-000017",
            "P-T03-12a",
            "P-T03--1",
            "T03-000017",
            "P-T03000017",
            "B01-T03-000017",
            "",
        ] {
            assert_eq!(
                check_provisional_reference(bad, "T03"),
                Err(OfflineRefusal::ProvisionalReferenceInvalid),
                "{bad}"
            );
        }
    }

    #[test]
    fn a_provisional_reference_has_a_till_code_and_a_counter() {
        for good in ["P-T01-000001", "P-A-1", "P-T20D2D0B-123456789"] {
            assert!(is_provisional_reference(good), "{good}");
        }
        for bad in [
            "",
            "P-",
            "P-T01",
            "P-T01-",
            "P--000001",
            "p-T01-000001",
            "B01-T01-000001",
            "P-T01-0000000001",
            "P-T0 1-000001",
            "P-t01-000001",
            "P-TOOLONGCODE-1",
            "P-T01-1a",
        ] {
            assert!(!is_provisional_reference(bad), "{bad}");
        }
    }
}
