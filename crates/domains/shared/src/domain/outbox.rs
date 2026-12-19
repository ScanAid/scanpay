//! Outbox delivery policy (04 §8.0.6, CR-9; Proposed values, decided as the
//! approach by Mwapsam 18 Dec 2026). Pure: the dispatcher in `db::outbox`
//! applies it.

use std::time::Duration;

/// Delivery attempts per event before it is dead-lettered (Proposed, 04
/// §8.0.6).
pub const MAX_ATTEMPTS: i32 = 10;

/// The longest wait between attempts (Proposed).
pub const MAX_BACKOFF: Duration = Duration::from_secs(300);

/// What to do after a failed delivery attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AfterFailure {
    RetryIn(Duration),
    DeadLetter,
}

/// After `attempt` (1 for the first) has failed: wait 1 s, doubling each
/// time, at most [`MAX_BACKOFF`]; dead-letter once [`MAX_ATTEMPTS`] have
/// failed.
pub fn after_failure(attempt: i32) -> AfterFailure {
    if attempt >= MAX_ATTEMPTS {
        return AfterFailure::DeadLetter;
    }
    let doublings = u32::try_from(attempt.saturating_sub(1))
        .unwrap_or(0)
        .min(16);
    AfterFailure::RetryIn(Duration::from_secs(1 << doublings).min(MAX_BACKOFF))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_wait_doubles_from_one_second() {
        let waits: Vec<AfterFailure> = (1..=5).map(after_failure).collect();
        assert_eq!(
            waits,
            [1, 2, 4, 8, 16].map(|s| AfterFailure::RetryIn(Duration::from_secs(s)))
        );
    }

    #[test]
    fn the_last_wait_before_the_dead_letter_is_256_seconds() {
        assert_eq!(
            after_failure(MAX_ATTEMPTS - 1),
            AfterFailure::RetryIn(Duration::from_secs(256))
        );
    }

    #[test]
    fn the_tenth_failure_dead_letters() {
        assert_eq!(after_failure(MAX_ATTEMPTS), AfterFailure::DeadLetter);
        assert_eq!(after_failure(MAX_ATTEMPTS + 3), AfterFailure::DeadLetter);
    }

    #[test]
    fn the_cap_holds_for_any_attempt_below_the_limit() {
        for attempt in 1..MAX_ATTEMPTS {
            match after_failure(attempt) {
                AfterFailure::RetryIn(wait) => assert!(wait <= MAX_BACKOFF, "{attempt}"),
                AfterFailure::DeadLetter => panic!("{attempt} dead-lettered early"),
            }
        }
    }
}
