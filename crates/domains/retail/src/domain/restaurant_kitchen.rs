//! Restaurant kitchen tickets (04 §8.4; V5, decided by Mwapsam 26 Dec 2026;
//! the ticket rules chosen 27 Dec 2026). Sending an order records a ticket of
//! what changed since the last one: lines never sent are new, lines whose
//! quantity or modifiers differ from what was sent are changed, and sent
//! lines since removed are removed. A line removed before it was ever sent
//! never reaches the kitchen. Cutting a sent line (removing it, or lowering
//! its quantity below what was sent) needs a reason and a caller holding
//! `till.manage`. Cancelling an order the kitchen has seen sends one last
//! ticket, marked cancelled, removing everything the kitchen has. Printing,
//! screens and course timing stay with clients.

use uuid::Uuid;

/// Why a kitchen command is refused. The codes are part of the API
/// contract; never change one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum KitchenRefusal {
    #[error("nothing changed since the last ticket")]
    NothingToSend,
    #[error("a cancelled order is never sent")]
    OrderCancelled,
    #[error("cutting a line the kitchen has needs a Manager or an Owner")]
    NotPermitted,
    #[error("cutting a line the kitchen has needs a reason")]
    ReasonRequired,
}

impl KitchenRefusal {
    pub fn code(self) -> &'static str {
        match self {
            Self::NothingToSend => "nothing_to_send",
            Self::OrderCancelled => "order_cancelled",
            Self::NotPermitted => "not_permitted",
            Self::ReasonRequired => "reason_required",
        }
    }
}

/// A line as it stands: its latest record, removed or not.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineNow {
    pub line_no: i16,
    pub seq: i32,
    /// `None` once removed.
    pub quantity: Option<i32>,
    pub modifiers: Vec<Uuid>,
}

/// A line as the kitchen last had it: its latest ticket line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineSent {
    pub line_no: i16,
    pub seq: i32,
    /// `None` when the kitchen was told it was removed.
    pub quantity: Option<i32>,
    pub modifiers: Vec<Uuid>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeKind {
    New,
    Changed,
    Removed,
}

impl ChangeKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::New => "new",
            Self::Changed => "changed",
            Self::Removed => "removed",
        }
    }
}

/// One line of a ticket: the record it reports and what the kitchen had.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    pub line_no: i16,
    pub seq: i32,
    pub kind: ChangeKind,
    pub quantity: Option<i32>,
    pub previous_quantity: Option<i32>,
}

/// What a ticket sent now would hold, by line number. Modifiers compare as
/// sets: their order on a line is not the kitchen's concern.
pub fn changes(now: &[LineNow], sent: &[LineSent]) -> Vec<Change> {
    let mut out: Vec<Change> = now
        .iter()
        .filter_map(|line| {
            let last = sent.iter().find(|s| s.line_no == line.line_no);
            let (kind, previous_quantity) = match (last, line.quantity) {
                (None, None) => return None,
                (None, Some(_)) => (ChangeKind::New, None),
                (Some(last), _) if last.quantity.is_none() => return None,
                (Some(last), None) => (ChangeKind::Removed, last.quantity),
                (Some(last), Some(quantity)) => {
                    if last.quantity == Some(quantity) && same_set(&last.modifiers, &line.modifiers)
                    {
                        return None;
                    }
                    (ChangeKind::Changed, last.quantity)
                }
            };
            Some(Change {
                line_no: line.line_no,
                seq: line.seq,
                kind,
                quantity: line.quantity,
                previous_quantity,
            })
        })
        .collect();
    out.sort_by_key(|c| c.line_no);
    out
}

/// What a cancelled order's last ticket holds (V5, decided by Mwapsam 27 Dec
/// 2026): every line the kitchen has, reported removed against what it had,
/// at the line's latest record. A line the kitchen never had, or was already
/// told was removed, is not on it; an order the kitchen never saw gets none.
pub fn cancel_changes(now: &[LineNow], sent: &[LineSent]) -> Vec<Change> {
    let mut out: Vec<Change> = sent
        .iter()
        .filter(|last| last.quantity.is_some())
        .filter_map(|last| {
            let line = now.iter().find(|l| l.line_no == last.line_no)?;
            Some(Change {
                line_no: last.line_no,
                seq: line.seq,
                kind: ChangeKind::Removed,
                quantity: None,
                previous_quantity: last.quantity,
            })
        })
        .collect();
    out.sort_by_key(|c| c.line_no);
    out
}

fn same_set(a: &[Uuid], b: &[Uuid]) -> bool {
    let mut a = a.to_vec();
    let mut b = b.to_vec();
    a.sort_unstable();
    b.sort_unstable();
    a == b
}

/// How many of a line the kitchen has: what was last sent, or none.
pub fn sent_quantity(sent: Option<&LineSent>) -> i32 {
    sent.and_then(|s| s.quantity).unwrap_or(0)
}

/// A line going from `sent` units in the kitchen to `new` units (0 for a
/// removal): a cut needs a caller holding `till.manage`, then a reason.
pub fn check_cut(
    sent: i32,
    new: i32,
    may_manage: bool,
    has_reason: bool,
) -> Result<(), KitchenRefusal> {
    if new >= sent {
        Ok(())
    } else if !may_manage {
        Err(KitchenRefusal::NotPermitted)
    } else if !has_reason {
        Err(KitchenRefusal::ReasonRequired)
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(n: u128) -> Uuid {
        Uuid::from_u128(n)
    }

    fn now(line_no: i16, seq: i32, quantity: Option<i32>, modifiers: &[u128]) -> LineNow {
        LineNow {
            line_no,
            seq,
            quantity,
            modifiers: modifiers.iter().copied().map(m).collect(),
        }
    }

    fn sent(line_no: i16, seq: i32, quantity: Option<i32>, modifiers: &[u128]) -> LineSent {
        LineSent {
            line_no,
            seq,
            quantity,
            modifiers: modifiers.iter().copied().map(m).collect(),
        }
    }

    #[test]
    fn a_cancel_ticket_removes_every_line_the_kitchen_has_against_what_it_had() {
        let lines = [
            now(1, 1, Some(2), &[]),
            now(2, 5, Some(4), &[7]),
            now(3, 6, None, &[]),
            now(4, 4, None, &[]),
            now(5, 8, Some(1), &[]),
        ];
        let kitchen = [
            sent(1, 1, Some(2), &[]),
            sent(2, 2, Some(3), &[]),
            sent(3, 3, Some(1), &[]),
            sent(4, 4, None, &[]),
        ];
        assert_eq!(
            cancel_changes(&lines, &kitchen),
            vec![
                Change {
                    line_no: 1,
                    seq: 1,
                    kind: ChangeKind::Removed,
                    quantity: None,
                    previous_quantity: Some(2),
                },
                Change {
                    line_no: 2,
                    seq: 5,
                    kind: ChangeKind::Removed,
                    quantity: None,
                    previous_quantity: Some(3),
                },
                Change {
                    line_no: 3,
                    seq: 6,
                    kind: ChangeKind::Removed,
                    quantity: None,
                    previous_quantity: Some(1),
                },
            ],
            "line 4 the kitchen knows is gone and line 5 it never had are not on it"
        );
    }

    #[test]
    fn an_order_the_kitchen_never_saw_gets_no_cancel_ticket() {
        assert!(cancel_changes(&[now(1, 1, Some(2), &[])], &[]).is_empty());
        assert!(cancel_changes(&[now(1, 2, None, &[])], &[sent(1, 2, None, &[])]).is_empty());
    }

    #[test]
    fn the_first_ticket_holds_every_live_line_and_skips_removed_ones() {
        let lines = [
            now(1, 1, Some(2), &[]),
            now(2, 3, None, &[]),
            now(3, 4, Some(1), &[7]),
        ];
        let got = changes(&lines, &[]);
        assert_eq!(
            got,
            vec![
                Change {
                    line_no: 1,
                    seq: 1,
                    kind: ChangeKind::New,
                    quantity: Some(2),
                    previous_quantity: None
                },
                Change {
                    line_no: 3,
                    seq: 4,
                    kind: ChangeKind::New,
                    quantity: Some(1),
                    previous_quantity: None
                },
            ]
        );
    }

    #[test]
    fn a_later_ticket_holds_only_what_changed() {
        let lines = [
            now(1, 1, Some(2), &[]),     // as sent
            now(2, 5, Some(3), &[]),     // quantity 1 -> 3
            now(3, 6, Some(1), &[8]),    // modifiers changed
            now(4, 7, None, &[]),        // removed after it was sent
            now(5, 8, Some(1), &[]),     // never sent
            now(6, 9, Some(2), &[2, 1]), // modifiers reordered only
            now(7, 10, Some(1), &[]),    // changed and changed back
        ];
        let kitchen = [
            sent(1, 1, Some(2), &[]),
            sent(2, 2, Some(1), &[]),
            sent(3, 3, Some(1), &[7]),
            sent(4, 4, Some(2), &[]),
            sent(6, 4, Some(2), &[1, 2]),
            sent(7, 4, Some(1), &[]),
        ];
        let got: Vec<(i16, ChangeKind, Option<i32>, Option<i32>)> = changes(&lines, &kitchen)
            .into_iter()
            .map(|c| (c.line_no, c.kind, c.quantity, c.previous_quantity))
            .collect();
        assert_eq!(
            got,
            vec![
                (2, ChangeKind::Changed, Some(3), Some(1)),
                (3, ChangeKind::Changed, Some(1), Some(1)),
                (4, ChangeKind::Removed, None, Some(2)),
                (5, ChangeKind::New, Some(1), None),
            ]
        );
    }

    #[test]
    fn a_removal_the_kitchen_already_has_is_not_sent_again() {
        let got = changes(&[now(1, 3, None, &[])], &[sent(1, 3, None, &[])]);
        assert!(got.is_empty());
    }

    #[test]
    fn the_kitchen_has_what_was_last_sent() {
        assert_eq!(sent_quantity(None), 0);
        assert_eq!(sent_quantity(Some(&sent(1, 1, Some(3), &[]))), 3);
        assert_eq!(sent_quantity(Some(&sent(1, 2, None, &[]))), 0);
    }

    #[test]
    fn cutting_a_sent_line_needs_a_manager_then_a_reason() {
        // Unsent or raised: anyone, no reason.
        assert_eq!(check_cut(0, 0, false, false), Ok(()));
        assert_eq!(check_cut(2, 3, false, false), Ok(()));
        assert_eq!(check_cut(2, 2, false, false), Ok(()));
        // A cut: who first, then why.
        assert_eq!(
            check_cut(2, 1, false, false),
            Err(KitchenRefusal::NotPermitted)
        );
        assert_eq!(
            check_cut(2, 0, false, true),
            Err(KitchenRefusal::NotPermitted)
        );
        assert_eq!(
            check_cut(2, 1, true, false),
            Err(KitchenRefusal::ReasonRequired)
        );
        assert_eq!(check_cut(2, 0, true, true), Ok(()));
    }
}
