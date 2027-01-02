//! Offline ticket sales (V2 and V17 for Transit, decided by Mwapsam 27 Dec
//! 2026): why a ticket sale a device made offline waits for a person instead
//! of becoming a paid sale when it syncs. Pure logic, no I/O.

/// The reasons a synced ticket sale is held, in their fixed order.
pub const HOLD_REASONS: [&str; 9] = [
    "too_old",
    "fare_changed",
    "trip_full",
    "seat_taken",
    "trip_departed",
    "trip_cancelled",
    "session_closed",
    "made_by_unverified",
    "sale_exists",
];

/// Where the sale's trip stood when the sale synced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TripAtSync {
    Scheduled,
    /// Departed, and whether the sale was made before it was marked so.
    Departed {
        made_before: bool,
    },
    Cancelled,
}

/// What the server found about a synced ticket sale.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SyncFacts {
    /// Made more than 72 hours ago.
    pub too_old: bool,
    /// A ticket's amount is not the fare in force when it was made, or no
    /// fare was in force then.
    pub fare_changed: bool,
    /// Its tickets would take the trip over its seats.
    pub over_capacity: bool,
    /// A numbered seat it gives is already held by a live ticket.
    pub seat_taken: bool,
    pub trip: TripAtSync,
    /// Every ticket was boarded when it was sold.
    pub all_boarded: bool,
    /// The sale goes on the syncing cashier's open session.
    pub session_open: bool,
    /// The session it says it was made in doesn't check out. Said instead of
    /// `session_closed`.
    pub made_by_unverified: bool,
    /// The sale id already names a sale (or a held sale).
    pub sale_exists: bool,
}

/// Why the sale is held; empty when it becomes a paid sale on arrival. A
/// departed trip holds it unless every ticket was boarded and the sale was
/// made before the trip was marked departed; a cancelled trip always holds.
pub fn hold_reasons(facts: SyncFacts) -> Vec<&'static str> {
    HOLD_REASONS
        .into_iter()
        .filter(|reason| match *reason {
            "too_old" => facts.too_old,
            "fare_changed" => facts.fare_changed,
            "trip_full" => facts.over_capacity,
            "seat_taken" => facts.seat_taken,
            "trip_departed" => matches!(
                facts.trip,
                TripAtSync::Departed { made_before } if !(made_before && facts.all_boarded)
            ),
            "trip_cancelled" => facts.trip == TripAtSync::Cancelled,
            "session_closed" => !facts.session_open && !facts.made_by_unverified,
            "made_by_unverified" => facts.made_by_unverified,
            _ => facts.sale_exists,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn clean() -> SyncFacts {
        SyncFacts {
            too_old: false,
            fare_changed: false,
            over_capacity: false,
            seat_taken: false,
            trip: TripAtSync::Scheduled,
            all_boarded: false,
            session_open: true,
            made_by_unverified: false,
            sale_exists: false,
        }
    }

    #[test]
    fn v17_a_clean_sale_on_a_scheduled_trip_is_not_held() {
        assert!(hold_reasons(clean()).is_empty());
    }

    #[test]
    fn v17_a_departed_trip_holds_unless_all_boarded_before_departure() {
        let departed = |made_before, all_boarded| SyncFacts {
            trip: TripAtSync::Departed { made_before },
            all_boarded,
            ..clean()
        };
        assert!(hold_reasons(departed(true, true)).is_empty());
        assert_eq!(hold_reasons(departed(true, false)), ["trip_departed"]);
        assert_eq!(hold_reasons(departed(false, true)), ["trip_departed"]);
        let cancelled = SyncFacts {
            trip: TripAtSync::Cancelled,
            all_boarded: true,
            ..clean()
        };
        assert_eq!(hold_reasons(cancelled), ["trip_cancelled"]);
    }

    #[test]
    fn v17_reasons_come_in_their_fixed_order() {
        let all = SyncFacts {
            too_old: true,
            fare_changed: true,
            over_capacity: true,
            seat_taken: true,
            trip: TripAtSync::Cancelled,
            all_boarded: false,
            session_open: false,
            made_by_unverified: false,
            sale_exists: true,
        };
        assert_eq!(
            hold_reasons(all),
            [
                "too_old",
                "fare_changed",
                "trip_full",
                "seat_taken",
                "trip_cancelled",
                "session_closed",
                "sale_exists"
            ]
        );
        let unverified = SyncFacts {
            session_open: false,
            made_by_unverified: true,
            ..clean()
        };
        assert_eq!(hold_reasons(unverified), ["made_by_unverified"]);
    }
}
