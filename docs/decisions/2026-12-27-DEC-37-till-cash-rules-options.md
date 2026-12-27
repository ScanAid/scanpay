# Decision pack: DEC-37 till and cash rules

- **Status: Open.** Drafted by Claude on 27 Dec 2026 for Mwapsam's decision. Nothing here is chosen or accepted, and no option is recommended: rounding and approval thresholds are finance questions (01 §9: "Open — product + finance").
- **Why now:** G1 criterion 2 (06 §5) says variances and refunds are approved "per DEC-37 (R7)". While DEC-37 is Open, accepting that row accepts the safe default, not a decision. It doesn't block G1, but it should be said plainly in the acceptance.
- **Sources:** 01 POS-15, POS-16 and §9 (DEC-37 row); 02 §6.6 and the cash refund journey; 04 `till_sessions`; 06 open-decision register; N1 for POS cash refunds (decided by Mwapsam 27 Dec 2026).

## What is built today (the safe default)

Verified from the code and tests (`crates/domains/retail/tests/till_sessions.rs`, `refunds.rs`; `crates/domains/workflow/tests/variance_approval.rs`, `refund_approval.rs`):

- **No rounding.** Amounts are integer ngwee, and change is the exact difference.
- **Every cash-up variance**, however small, holds the session in `counting` (`409 variance_needs_approval`) until an Owner or Manager other than the counter approves it, or a matching recount closes it.
- **Every cash refund** needs an approval by an Owner or Manager who isn't the requester before it can be paid out.
- **N1 exception (decided):** an organization with exactly one active member approves its own refunds, variances and held offline sales, audited as self-approved.
- **Phase 5 only:** cash is blocked while a provider tender is unresolved. Not built, and not needed before Phase 5.

## The questions DEC-37 has to answer

1. **Rounding.** Is cash rounded at the till, and to what step?
2. **Variance threshold.** Does a variance below some amount close the session without approval?
3. **Refund threshold.** Does a cash refund below some amount skip approval?

Each question can be answered independently.

## Options and consequences

### A. Adopt the built default as the decision

- **Effect:** no code or schema change. The G1 row is accepted against a decision rather than a default.
- **Consequences:**
  - Every cent of difference at cash-up needs a second person. That is strict in a busy shop.
  - Every refund needs a second person, except in a one-member organization (N1).
  - It is the most conservative position against R7 ("two people for sensitive actions").
- **Reversible:** yes. Thresholds can be added later as start-dated policy rows.

### B. Variance and/or refund thresholds

- **Effect:** a variance or refund at or below an amount set per organization (or for the deployment) closes or pays out without approval. Above it, approval as now.
- **Engineering:** a start-dated policy table (CLAUDE.md: time-based policy is immutable start-dated rows), so **a migration** needing condition 8. Plus a command to set it, an audit record when an amount is skipped, tests for each boundary (at, below and above the threshold), and changes to 01, 02, 04 and 05. Roughly 2–4 days.
- **Consequences:**
  - Less friction.
  - Small differences and refunds then happen with one person. That is a deliberate narrowing of R7 and needs to be written down as such.
  - It creates a path for many small refunds just under the limit. Mitigations would be a daily cap per cashier and a report of refunds under the threshold. Each is itself a decision.
- **Who decides the amounts:** finance. Claude should not propose figures.

### C. Cash rounding

- **Effect:** the cash due, or the change, is rounded to a step.
- **Engineering:** a rounding rule in the pure sale logic, a rounding line or figure on the sale and receipt so the books still add up, report and export changes, and probably **a migration** for the rounding figure. Interacts with V23 tax (prices include tax, rounded half-up) and with V25 split tenders. Roughly 3–5 days.
- **Consequences:**
  - Matches what cashiers can physically give.
  - Every report and export has to show the rounding so cash-up still reconciles.
  - The tax figures must state whether they come before or after rounding (a V23 question for finance).
- **Needs first:** the step to round to, and whether rounding applies to cash only or to all tenders. Both are finance or regulatory facts that Claude cannot supply.

## What the decision needs to state

For each of the three questions: the answer, who decided it, from when it applies, and, for B or C, the amounts or step and who may change them. After the decision, 01 §9, 06 §6, 02 and 04 are updated together, and B or C goes through the normal TDD and migration process.
