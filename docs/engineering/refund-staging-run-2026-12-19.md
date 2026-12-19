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

**Result (run by Mwapsam on the staging host, 19 Dec 2026, after the retest):** 5 rows.

| occurred_at (UTC) | producer | action | target_type | actor | outcome | is_requester | is_executor |
| --- | --- | --- | --- | --- | --- | --- | --- |
| 17:17:04.226 | retail | `request_cash_refund` | cash_refund | user `01a28da2-634d…` (Cashier) | succeeded | t | t |
| 17:17:05.181 | workflow | `request_approval` | approval_request | system | succeeded | | |
| 17:17:39.773 | workflow | `approve_request` | approval_request | user `01a28da2-57d0…` (Owner) | succeeded | f | f |
| 17:17:40.278 | retail | `record_refund_decision` | cash_refund | system | succeeded | | |
| 17:17:58.795 | retail | `execute_cash_refund` | cash_refund | user `01a28da2-634d…` (Cashier) | succeeded | t | t |

What it shows:
- **Attribution confirmed.** The one refund traces to its requester, its approver and the cashier who paid it out. The Cashier requested it and also paid it out, as the opener of the till session, so both flags are true on both rows: R7 forbids only the requester deciding. The approver is a different person, the Owner.
- **`record_return`** isn't listed because it targets the return, not the refund or the approval; the query doesn't ask for it.
- **No refused attempt is listed**, although this run made several against this refund (an early payout refused `refund_not_authorized`, the Owner at the other terminal refused `not_permitted`, two more payouts refused `refund_not_authorized`). That is defect 6.

## Defects and gaps

1. **No insufficient-cash check on payout: a release blocker (Mwapsam). Fixed (commit baebbaf) and retested on staging on 19 Dec 2026; see "Retest after the fixes". Closing it is Mwapsam's decision.** The payout now locks the till session `FOR UPDATE` and is refused `409 insufficient_cash` when the session's expected cash is below the refund. Nothing is paid or recorded, and the refund stays `authorized`. Tests: `pos15_a_payout_is_refused_when_the_till_holds_too_little_cash`, `pos15_concurrent_payouts_never_spend_the_same_cash_twice` (two payouts at once: exactly one succeeds), the API's `pos15_a_payout_the_till_cant_cover_is_refused_insufficient_cash`, and a domain unit test. No negative-cash case was forced on staging.
2. **Wrong wording in the `self_approval` message for refunds. Fixed (commit baebbaf) and seen on staging.** It now reads "you can't approve or reject your own refund or your own count; another Owner or Manager must decide it". The `self_approval` code is unchanged.
3. **One request is left pending.** The Owner's own K12 refund (`refund2`, made for the self-approval check) stays `requested` with its approval pending, because only another Owner or Manager can decide it and the organization has none. It's kept as an unresolved test record: once a second approver exists, it is decided through the normal audited workflow, never deleted or rewritten (Mwapsam).
4. **Audit attribution: confirmed on staging and closed by Mwapsam (19 Dec 2026)** (see "Who did what").
5. **Manager-role authorization not proven on staging.** The Owner did the Manager steps. Tests cover the Manager role (`crates/domains/retail/tests/refunds.rs`), but this run doesn't.
6. **Business refusals of sensitive commands weren't audited: a gap against 05, found from the audit query. Fix approved by Mwapsam, built test first, committed (f04f1e3) and deployed (19 Dec 2026), and seen working on staging (see "Refusal audit check after the fix"); the rules are in 05 §4 TX-8, "Refusal audit records". Closing it is Mwapsam's decision.** 05 §4 (TX-2 step 11 and the error table) says a business refusal of a sensitive command writes a refusal audit record. `crates/tx/src/command.rs` doesn't: on `Decision::Refuse` it rolls back to the savepoint and stores the refusal on the command key only. So `refund_not_authorized`, `insufficient_cash`, `self_approval` and every other business refusal of a sensitive command are kept in the domain's `command_keys`, not in `shared.audit_records`. Authorization refusals (`not_permitted`) of sensitive commands *are* audited (R-05), but without a target, so the query above can't find them. This applies to every sensitive command, not only refunds; it predates this slice.

## Cleanup

Done on the server, not only by deleting local copies:
- both cashier sessions signed out;
- both terminals revoked;
- both people's sign-ins ended, by reusing a spent refresh token, which ends the whole sign-in. Afterwards, the access tokens, both refresh tokens and the cashier token all answered `401`.

The local keys and tokens were then deleted.

## Retest after the fixes (19 Dec 2026, 17:42–17:46 UTC)

Run against commit baebbaf, deployed by Mwapsam, after the smoke suite passed 20 of 20. Same organization and till (T09), same two phones (codes read from the sandbox outbox), two newly enrolled terminals. No real money, no customer data; no negative-cash state was forced: the server refused it.

| Step | Result |
| --- | --- |
| Session S2 opened on a K0 float; sale 2 × K12; closed counting K24 | Closed, variance 0 |
| Session S3 opened on a K5 float | Expected cash 500 |
| Owner records a return of both units (K24); Cashier requests a K24 refund; Owner approves | Refund `01a28f67-a55c-71fb-88a0-7d39cf1e15d8` `authorized` |
| **The opener pays out K24 with K5 in the till** | **`409 insufficient_cash`**, "the till doesn't hold enough cash for this refund" |
| Same key again | Same stored refusal |
| After the refusal | Refund still `authorized`; expected cash still 500 (no `refund_out` recorded) |
| Sale 2 × K12 in S3 | Expected cash 2900 |
| The refused key again | Still the stored `insufficient_cash` (a stored refusal is final for its key) |
| New key | `200`, paid; expected cash 500 |
| Another new key | `409 refund_not_authorized` (already paid) |
| Owner approves their own pending K12 refund (defect 3's record) | `403 self_approval`, with the new wording; the request stays pending, unchanged |
| S3 closed counting K5 | Closed, variance 0 |

Not covered on staging: concurrent payouts (the database test covers them; a race over the internet would prove little).

Cleanup on the server: both terminals revoked, which ended both cashier sessions; both sign-ins ended by refresh reuse. Afterwards every access, organization and cashier token answered `401`. The local keys and tokens were deleted.

## Refusal audit check after the fix (19 Dec 2026, 18:34 UTC)

Run against commit f04f1e3 (defect 6), deployed by Mwapsam. Same organization; the two phones signed in with codes from the sandbox outbox, and one newly enrolled terminal on T09. Two refusals that change nothing:
1. The Cashier at the terminal pays out the K24 refund already paid out: `409 refund_not_authorized`.
2. The Owner approves their own pending K12 refund (defect 3's record): `403 self_approval`. The request stays pending, unchanged.

Mwapsam then queried `shared.audit_records` on the host for refused rows in the organization since 18:00 UTC. Two rows, both as expected:

| occurred_at (UTC) | producer | action | target | actor | device | refusal_code |
| --- | --- | --- | --- | --- | --- | --- |
| 18:34:38.023 | retail | `execute_cash_refund` | `cash_refund` `01a28f4e-9f5f-751f-8471-785258227ba4` | Cashier `01a28da2-634d…` | `01a28f95-8efc-773e-9b06-2ff4d885e48c` | `refund_not_authorized` |
| 18:34:40.846 | workflow | `decide_approval` | `approval_request` `01a28f4f-0118-7653-9e63-353e68248977` | Owner `01a28da2-57d0…` | none (not at a terminal) | `self_approval` |

Each refusal is audited once, with its producer, the command as its action, the record it named, the actor, and the device for the terminal command.

Cleanup on the server: the cashier session signed out, the terminal revoked, both sign-ins ended by refresh reuse; afterwards every token answered `401`. The local keys and tokens were deleted.
