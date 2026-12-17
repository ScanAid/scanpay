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
| 3 | DEC-31 decided | Decision log entry; permission column of 05 §2 filled in | Met 17 Dec 2026 (owner decision; no security review yet) |
| 4 | ADR-017 accepted | ADR status Accepted, with its review | Accepted 17 Dec 2026 by the owner; **review not done** |
| 5 | Shared-domain specification reviewed | Review record for 04 §8.0 **and** 05 §4 "Transaction primitives", naming the reviewers, including security, with §2 below completed | Met for building: owner review by Mwapsam completed 17 Dec 2026 (not independent). R-04 to R-11 decided 17 Dec 2026; the independent review is a G1 exit criterion |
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

## 4. Preliminary findings on 04 §8.0 and 05 §4 (17 Dec 2026)

**These findings are not the condition 5 review.** Claude wrote them at the product owner's request, as input for the engineering lead and security reviewer. Condition 5 is met only by their own review record. Each finding is Open until the reviewers accept, change or reject it. R-04 to R-11: every recommended option accepted by Mwapsam, 17 Dec 2026 (`docs/decisions/2026-12-17-R-04-R-11-options.md`); tests still to write.

**Checks that pass on the text** (to confirm in review): memberships and roles stay in `organization`; CR-2 adds no column; DEC-31 and ADR-017 are consumed, not invented; device and cashier identity are separate; the five per-command checks (TX-5) are listed; a supervisor override records both people; audit and outbox are INSERT-only by default; refusals and replays are specified.

| # | Severity | Finding | Where | Suggested resolution (the reviewers decide) |
| --- | --- | --- | --- | --- |
| R-01 | Blocking; **decided 17 Dec 2026** (organization bound to the session; 04 §8.0.3–8.0.4, 05 §2 and TX-2 updated) | **How a user's organization is chosen is undefined.** TX-2 says `organization_id` comes from a server-side session record, but `user_sessions` carry no organization, and a user may belong to several. A business-workspace request has no defined way to name its organization without trusting the request | 04 §8.0.2; 05 TX-2, §2 Authorization | Either an organization-scoped session issued by a `select_organization` command after a membership check, or the request names a *candidate* organization that TX-5 always checks against an active membership. Record the choice in 04 and 05 |
| R-02 | Blocking; **resolved in design 17 Dec 2026** by ADR-017 A2 (tests still to write) | **Authentication can't read the tables it needs.** Devices and cashier sessions are tenant tables with RLS forced, but a device is authenticated before any organization context exists | 04 §8.0.2–8.0.3; 05 TX-2 step 1 | A narrow lookup by credential (a view or function returning only device, organization and status) under a dedicated authentication role. This belongs in ADR-017, and possibly ADR-019 if it's a definer function |
| R-03 | Blocking; **resolved in design 17 Dec 2026** by ADR-017 A3 (tests still to write) | **Platform workers can't see across organizations.** The outbox dispatcher and the job claimer must read and update rows of every organization (`published_at`, attempts, leases). RLS is forced, ADR-017 forbids BYPASSRLS, and TX-9 denies UPDATE on the outbox. Platform rows with a null organization aren't covered either | 04 §8.0.6–8.0.7; 05 TX-9 | Dedicated dispatcher and job-claim roles with explicit RLS policies (SELECT plus UPDATE of delivery columns only), stated in ADR-017 or ADR-019, with tests |
| R-04 | Should fix; **decided 17 Dec 2026** (decision pack) | **The revocation guarantee is overstated.** TX-2's note says running authorization inside the transaction stops a just-suspended membership slipping through. At READ COMMITTED it only stops revocations committed *before* the check; one committing between the check and the commit isn't prevented | 05 TX-2 note, TX-6 | State the bound plainly (a command already past its check may complete), and name the commands that need more: a share lock on the membership through a granted contract, or SERIALIZABLE |
| R-05 | Should fix; **decided 17 Dec 2026** (decision pack) | **The audit path for authorization refusals is unspecified.** TX-8 writes it "in a separate `CommandTx` on shared's audit path" without saying which role and which organization context, and for `organization_mismatch` the organization is ambiguous | 05 TX-8 | An audit-only transaction under a shared audit role, with the device's organization as context and both organization ids in the record |
| R-06 | Should fix; **decided 17 Dec 2026** (decision pack) | **Enrollment codes can be brute-forced.** `enroll_device` is called without a user session, and nothing sets the code's entropy or an attempt limit | 04 §8.0.3–8.0.4 | Set the code length and entropy, attempt limits per IP and per organization, and invalidation after repeated failures; add a test |
| R-07 | Should fix; **decided 17 Dec 2026** (decision pack) | **The error code differs between documents.** 05 §2 rule 5 and TX-7 say `409 idempotency_mismatch`; 02, 04, the 05 endpoint list and 06 P02 say `idempotency_conflict` | 02, 04, 05, 06 | Choose one name and use it everywhere |
| R-08 | Should fix; **decided 17 Dec 2026** (decision pack) | **Most CR rows have no test.** 04 §8.0.10 names sections, but only CR-5, CR-9 and CR-10 name a test. CR-1, 2, 3, 4, 6, 7, 8 and 11 need named tests | 04 §8.0.10 | Add a named test for each |
| R-09 | Should fix; **decided 17 Dec 2026** (decision pack) | **Automatic retry assumes command handlers have no side effects.** TX-6 re-runs the whole command after `40001` or `40P01`. That's safe only if handlers have no effect outside the database | 05 TX-6 | State that handlers have no non-database effects (external effects go through the outbox), and add a test |
| R-10 | Note (condition 6); **decided 17 Dec 2026** (decision pack) | **Cashier switch versus till session.** Signing in a new cashier ends the previous cashier session, but retail's till session is opened by a membership. Whether cash accountability transfers isn't stated | 04 §8.0.2; 04 §8.4 | Cross-check in the whole-set review |
| R-11 | Note; **decided 17 Dec 2026** (decision pack) | **Two documents give different orders.** 04 §8.0.8 authorizes before "begin"; 05 TX-2 authorizes inside the transaction | 04 §8.0.8; 05 TX-2 | Reviewers choose one, together with R-04 |
