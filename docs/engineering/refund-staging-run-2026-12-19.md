# Returns and cash refunds: staging run, 19 Dec 2026

**Status: staging run accepted by Mwapsam on 19 Dec 2026 as evidence that the tested workflow behaves correctly. This is not acceptance for merchant release:** till cash sufficiency (a release blocker) and audit attribution were left outstanding (see "Defects and gaps"). It covers the Phase 2 slice for returns and cash refunds (POS-14, POS-15) end to end on staging. It is not independently reviewed, and nothing here is Verified (`docs/engineering/verification.md`).

## Environment

- Staging at `https://scanpayzambia.com`, built from `main` at `e574a9c`, with migrations `20261219000005`–`0007` applied.
- Requests were sent with `curl` from a developer machine. Sign-in codes came by SMS through the Africa's Talking sandbox and were read from its outbox. Codes and tokens are not recorded here.
- Test organization: "Kabwe Refunds (E2E test)" (`01a28f4d-1149-7459-80d1-4c3e3b61a3ea`), created for this run. It stays on staging, and its records are kept.
- People, each signed in with their own phone:
  - **Owner:** the founder. They record returns and approve refunds; Manager steps were done by the Owner, who holds the same permissions.
  - **Cashier:** invited and accepted during the run.
- Till `T09` "Refund E2E till", with two terminals enrolled to it:
  - terminal 1, where the Cashier works;
  - terminal 2, where the Owner works.
- Product "Refund E2E Soda" at K12. No real customer data and no real money.

## Results

| Stage | Request | Expected | Got |
| --- | --- | --- | --- |
| 1 Sale | The Cashier opens the till with a K100 float and sells 3 × K12 (received K50, change K14) | Completed; expected cash K136 | `200`, receipt `B01-T09-000001`; expected cash 13600 |
| 2 Return | Return 4 of the 3 sold | Refused | `409 exceeds_returnable` |
| | The Cashier records a return | Refused (Cashier lacks `return.authorize`) | `403 not_permitted` |
| | The Owner returns 2 | Recorded at K24, priced from the sale | `201`, `amount_minor` 2400; a same-key replay returned the same |
| | Return 2 more (2 + 2 > 3) | Refused | `409 exceeds_returnable` |
| | Check whether the return created a refund | No refund and no change in cash | Expected cash still 13600; no pending approvals |
| 3 Request | The Cashier asks for K24.01 against the K24 return | Refused | `409 exceeds_refundable` |
| | The Cashier asks for K24 | `requested` | `201`; a same-key replay returned the same |
| | The Cashier asks for K1 more on the same return | Refused | `409 exceeds_refundable` |
| | The Cashier pays out before approval | Refused | `409 refund_not_authorized` |
| | workflow opens an approval request | One `cash_refund` request | Listed within 4 s, `amount_minor` 2400 |
| 4 Approval | The Owner requests a K12 refund on a second return and approves it themselves | Refused (R7, no exception for a sole Owner) | `403 self_approval` |
| | The Cashier approves the Cashier's refund | Refused | `403 not_permitted` |
| | The Owner approves the Cashier's refund | Approved; the refund becomes `authorized` | `200 approved`, and a same-key replay returned the same. The refund was `authorized` with the approval's id |
| 5 Payout | The Owner, at terminal 2 on the same till, who didn't open the session, pays out | Refused | `403 not_permitted` |
| | The Cashier, who opened the session, pays out | `executed`, once | `200`, with `executed_by_user_id` the Cashier and `till_session_id` the session; expected cash 11200 |
| | The same key again | The stored answer | `200`, the same refund |
| | A new key, twice | Refused, with no second cash movement | `409 refund_not_authorized` both times; expected cash still 11200 |
| 6 Cash-up | Count K112 (K100 float + K36 sale − K24 refund) | Closes with no variance | `200 closed`; expected 11200, counted 11200, variance 0 |

All five workflow stages succeeded, and the totals reconcile: float K100, sale K36 and refund K24 give K112. Duplicate payout protection was shown three ways: a same-key replay returned the stored refund, and two new-key attempts were refused with expected cash unchanged.

## Who did what

The refund itself records two of the three people:
- the requester, as the Cashier's `requested_by_user_id`;
- the executing cashier, as `executed_by_user_id`;
- the approver only indirectly: the refund carries the workflow approval's id (`approval_id` `01a28f4e-a31b-7258-bec8-03a706cb36b3`), and that approval holds the approver.

The audit records are in `shared.audit_records`. This run couldn't read them, because the API exposes no audit read and the database isn't reachable from outside the host. To check, on the staging host as an admin role, that the one refund traces to all three people:

```sql
WITH r AS (
  SELECT id, approval_ref, organization_id, requested_by_user_id, executed_by_user_id
  FROM retail.cash_refunds WHERE id = '01a28f4e-9f5f-751f-8471-785258227ba4'
)
SELECT a.occurred_at, a.producer, a.action, a.target_type, a.actor_kind, a.actor_ref,
       a.outcome, a.refusal_code,
       a.actor_ref = r.requested_by_user_id AS is_requester,
       a.actor_ref = r.executed_by_user_id  AS is_executor
FROM shared.audit_records a JOIN r ON a.organization_id = r.organization_id
WHERE a.target_id IN (r.id, r.approval_ref)
ORDER BY a.occurred_at;
```

It should show, at least:
- `request_cash_refund` by the Cashier (`is_requester`);
- `approve_request` on the `approval_request` by the Owner, an `actor_ref` that is neither requester nor executor;
- `record_refund_decision` by the system;
- `execute_cash_refund` by the Cashier (`is_executor`);
- the refused payout attempts (`refund_not_authorized` by the Cashier, `not_permitted` by the Owner).

The rows that should be there:
- `record_return` (the Owner);
- `request_cash_refund` (the Cashier);
- the approval decision on the `approval_request` (the Owner);
- `record_refund_decision` (system);
- `execute_cash_refund` (the Cashier);
- refused attempts by the people above.

These rows are covered by tests (`crates/domains/retail/tests/refunds.rs`), but on staging they are **not yet confirmed**.

## Defects and gaps

1. **No insufficient-cash check on payout: a release blocker (Mwapsam). Fixed in the working copy on 19 Dec 2026, not yet deployed or retested on staging.** The payout now locks the till session `FOR UPDATE` and is refused `409 insufficient_cash` when the session's expected cash is below the refund. Nothing is paid or recorded, and the refund stays `authorized`. Tests: `pos15_a_payout_is_refused_when_the_till_holds_too_little_cash`, `pos15_concurrent_payouts_never_spend_the_same_cash_twice` (two payouts at once: exactly one succeeds), the API's `pos15_a_payout_the_till_cant_cover_is_refused_insufficient_cash`, and a domain unit test. No negative-cash case was forced on staging.
2. **Wrong wording in the `self_approval` message for refunds. Fixed in the working copy.** It now reads "you can't approve or reject your own refund or your own count; another Owner or Manager must decide it". The `self_approval` code is unchanged.
3. **One request is left pending.** The Owner's own K12 refund (`refund2`, made for the self-approval check) stays `requested` with its approval pending, because only another Owner or Manager can decide it and the organization has none. It's kept as an unresolved test record: once a second approver exists, it is decided through the normal audited workflow, never deleted or rewritten (Mwapsam).
4. **Audit attribution: outstanding.** The query above has to be run on the host and its result recorded here.
5. **Manager-role authorization not proven on staging.** The Owner did the Manager steps. Tests cover the Manager role (`crates/domains/retail/tests/refunds.rs`), but this run doesn't.

## Cleanup

Done on the server, not only by deleting local copies:
- both cashier sessions signed out;
- both terminals revoked;
- both people's sign-ins ended, by reusing a spent refresh token, which ends the whole sign-in. Afterwards, the access tokens, both refresh tokens and the cashier token all answered `401`.

The local keys and tokens were then deleted.
