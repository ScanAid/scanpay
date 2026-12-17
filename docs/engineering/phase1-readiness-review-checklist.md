# Phase 1 readiness review checklist

- **Status:** Proposed (17 Dec 2026). A working checklist, not a decision.
- **Owner:** Engineering lead
- **Used for:** Phase 1 entry conditions 5 and 6 (06 §2A). The eight conditions in 06 §2A are the controlling list. This checklist adds no conditions; it says what each review checks and what evidence closes it.

A box is ticked only with evidence: a review record, a decision reference or a passing test. Saying it's done doesn't count.

## 1. Evidence register for the entry conditions

| # | Condition (06 §2A) | Evidence that closes it | State on 17 Dec 2026 |
| --- | --- | --- | --- |
| 1 | 00 updated through CR-00-01 | 00 v1.3; CR-00-01 decision table; 06 decision log | **Met** |
| 2 | Every external document has an accountable owner and an owner-committed target date | 06 §6 table complete | Open: the client repos and 03 row has no target date |
| 3 | DEC-31 decided | Decision log entry; permission column of 05 §2 filled in | Open |
| 4 | ADR-017 accepted | ADR status Accepted, with its review | Proposed (option B) |
| 5 | Shared-domain specification reviewed | Review record for 04 §8.0 **and** 05 §4 "Transaction primitives", naming the reviewers, including security, with §2 below completed | Draft 0.1 written; not reviewed |
| 6 | 01–06 reviewed as one set, after 1–5 | Review record with the version of each document and §3 below completed | Open |
| 7 | Specs accepted **and** Phase 1 authorised | Two separate decision log entries | Open |
| 8 | Build discipline (TDD, OPEN-CODE, enforced migration review) | Branch protection and a code-owner rule for `migrations/`, configured before the first migration | Rule applies; enforcement not configured |

Conditions 3, 4 and 5 can run in parallel; condition 5 must end consistent with 3 and 4.

## 2. Condition 5: joint review of 04 §8.0 and 05 §4

The review checks that the transaction rules in 05 §4 really enforce what 04 §8.0 claims.

**Ownership**
- [ ] Memberships and role assignment are owned by `organization`. `shared` stores no role and reads membership only through organization's contract view.
- [ ] `shared` adds no `verification_status` (CR-2). The KYB summary stays in `organization`.
- [ ] The role set and permissions come from DEC-31, and the database roles from ADR-017. Neither document invents its own.

**Identity and authorization**
- [ ] Device identity and cashier identity are separate records and separate credentials.
- [ ] Every POS command runs the five checks in 05 TX-5: device active, organizations match, cashier session active, membership active, role permits.
- [ ] A suspended or revoked membership refuses the next command on an existing cashier session (`tx_03`).
- [ ] A supervisor override records both the supervisor and the original cashier.
- [ ] A valid user credential alone never authorizes a till.
- [ ] Order: 05 TX-2 runs authorization inside the transaction; 04 §8.0.8 lists it before. The reviewers agree one order and both documents state it.

**Transactions**
- [ ] Domain code gets only typed handles; the CI rule in TX-1 is specified precisely enough to implement.
- [ ] Where the transaction types live: option (a) or (b) in TX-12 chosen by the engineering lead.
- [ ] Tenant context comes only from server-side records; RLS reads `current_setting(…, true)`; a missing context shows no rows.
- [ ] The authorization-versus-revocation race is closed: the check and the command share one snapshot, or the command declares SERIALIZABLE where Baseline 2.0 requires it.
- [ ] Concurrent duplicates execute once; replays return the stored result or refusal; authorization refusals aren't stored.
- [ ] Business change, audit and outbox commit or roll back together; a sensitive command can't commit without audit.
- [ ] Retries are bounded and limited to `40001` and `40P01`. The 5 s timeout and 3 retries stay Proposed until workload and failure tests support them.

**Shared infrastructure**
- [ ] Audit and outbox: producers INSERT only, for their own organization and producer value; no UPDATE or DELETE (ADR-019 safe default).
- [ ] Jobs can't run outside their organization: each handler runs in a `CommandTx` with the job's `organization_id` as context.
- [ ] Dead-lettered events and jobs stay visible and alert; replay is deduplicated (CR-9).

**CR-1 to CR-11**
- [ ] Each row of 04 §8.0.10 names a test as well as a section; CR-7 and CR-8 stay marked as depending on ADR-017 and ADR-019 until those are accepted.

**Tests**
- [ ] `shr_01`–`shr_16` and `tx_01`–`tx_09` are complete, named, and runnable only against real PostgreSQL with the real roles.

**Separate from this review** (not reopened here): database role creation wording (aligned after ADR-017), D-13 file store (not in Phase 1).

## 3. Condition 6: whole-set review of 01–06

Check against the Phase 1 scope in 06 §2A only. Future-phase questions (D-09, D-10, D-12, D-13, Phase 5) block only their own capabilities and are not reopened.

| Document | Check |
| --- | --- |
| 00 v1.3 | POS first; regulatory boundary; tender origins; gate meanings match 06 |
| 01 | Phase 1 requirements and dependencies match 06 §2A and 04 §8.0 |
| 02 | Phase 1 journeys name the API calls and refusal codes in 05 §2 and TX-5 (including `membership_inactive`, `organization_mismatch`) |
| 03 | Owned by the client teams; only the backend status vocabulary is checked |
| 04 | §8.0 and §8.4 agree on devices, cashier sessions and till sessions |
| 05 | §2 endpoints and §4 transaction rules match the accepted DEC-31 and ADR-017 |
| 06 | Entry conditions, register statuses and decision log are accurate |
| `CLAUDE.md`, `migrations/README.md`, shared README | Match the accepted ADR-017 (role creation outside migrations, if accepted) and 04 §8.0 |

**Phase 1 scope guard.** The review confirms Phase 1 stays as 06 §2A defines it:
- cash only
- voids before tender only
- the minimum product catalogue

Inventory, returns and refunds are Phase 2, and offline is Phase 3. No Phase 1 requirement may depend on a payment provider.
