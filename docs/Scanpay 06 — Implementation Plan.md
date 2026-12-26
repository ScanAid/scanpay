# Scanpay 06 — Implementation Plan

Oct 18, 2026 · @TCS · v1.3, 17 Dec 2026

## 1. Approach

**Version 1.3 (17 Dec 2026): POS-first, provider-agnostic.** This version replaces the payments-first plan of v1.2.

**Owner decisions:**
- **V1 (15 Dec 2026):** Scanpay is one unified POS platform, retail first. **Amended 17 Dec 2026:** four products (Retail, Restaurant, Fuel, Transit) on one platform, one per organization, each with its own transaction lifecycle as a module inside `retail`. The amended sections are Proposed until the 01–06 review; the amendment authorises no Phase 4 implementation, no migration and no change to Phase 1.
- **V22 (15 Dec 2026):** payments are Phase 5, and no POS feature depends on a provider.
- **Freeze process removed (15 Dec 2026):** replaced by rule OPEN-CODE (§2A).
- **Backend only (17 Dec 2026):** this repo holds the backend only.

**Approving this rewrite implies no implementation or migration work.** Building starts only after the rewritten 01–06 are reviewed and approved.

**The test for every Phase 1–4 requirement:**

> Scanpay must be a useful, complete POS product even if no payment provider ever integrates with it.

**Regulatory position (verbatim in 01 and CLAUDE.md):**

> Scanpay is POS software. During Phases 1–4, Scanpay does not initiate payment transactions, receive or hold customer funds. Before any Phase 5 payment integration is enabled beyond sandbox, written legal confirmation and the relevant provider approvals are required.

**Governed by 00 for its rules and invariants.** 00's R1–R8 and I1–I11 govern, and so do Baseline 2.0's R1–R10 as summarised in `CLAUDE.md` (the two documents number their rules differently). 00 v1.3 (17 Dec 2026, through CR-00-01) follows the POS-first direction.

This is a greenfield build: a Rust backend in this repo, and clients in separate repos. There is no data migration; the old system is retired under §4.

*Business summary.* Build a POS that businesses can run on every day, with cash. Pilot it with real merchants. Then add industries. Add payment integrations last, behind legal and provider approval.

### Working rules

- Each gate has written exit criteria (§5). The gate review is a meeting with evidence, signed off by product, engineering and operations.
- **Nothing unlocks automatically when a phase begins.** Each capability is enabled only after its Open decision is settled and its tests pass. Until then it stays off behind configuration (OPEN-CODE).
- **TDD is mandatory.** Every requirement is proven by tests written before the code (red → green → refactor). The traceability table (§5) names those tests.
- **Evidence levels.** Every traceability row carries one: Designed · Simulated · Sandbox · Production-approved. None of these means Verified until gate 3 (§2A).
- The old system is retired under the controls in §4; its code and data are not carried forward.
- Estimates are produced at the end of Phase 0 and re-forecast at every gate.

## 2. Phase 0 (Discovery)

| Workstream | Output | Owner (to assign) |
| --- | --- | --- |
| Legacy containment | Every legacy credential rotated or revoked; old code read for lessons only; outstanding merchant balances and unresolved payments listed for settlement | Engineering lead |
| Clean foundations | Repositories, environments, CI/CD, secrets management, the Rust service skeleton, PostgreSQL with service roles (ADR-017) | Engineering |
| POS decisions | V4a, V20, V29, V23, V25, U6, DEC-31 and DEC-37 each get an owner and a decision point (§6) | Product |
| API contract | The Phase 1 API contract drafted (05 §2): schemas, auth, refusal codes, idempotency, pagination, versioning | Engineering lead |
| Pilot preparation | ZRA receipt position (Smart Invoice) for pilot merchants; data-protection basics; pilot success measures (V26) | Product + compliance |
| Infratel confirmation | Written confirmation of the arrangement, data locations, security controls and DR site; proposed RPO/RTO. PostgreSQL is self-managed by Scanpay (decided 21 Oct), so backups, WAL archiving and restore drills are Scanpay's | Engineering lead |
| Provider requests (Phase 5 input, non-blocking) | Questions to MTN (V7, V9, V11), Zamtel (V12, V13) and, later, Airtel (V18); legal question (V6). See `docs/providers/` | Partnerships + legal |
| Estimates | Sized backlog for Phase 1; first forecast for Phases 2–4 | Engineering + product |

**Exit:** all of the above documented and reviewed. Every Phase 1 Open decision has a named owner, a decision point and a safe default (§6).

### 2A. Architecture design (OPEN-CODE replaces the freeze gate)

The system is designed domain by domain (Baseline 2.0 §16). **There is no freeze gate:** it was removed by the owner on 15 Dec 2026.

**Rule OPEN-CODE (Proposed, engineering lead):**
- Code and tables may be built for any domain designed in 04.
- An **Open** decision is never coded as if decided. Either the behaviour isn't built yet, or it's built with its documented safe default behind configuration, with a test proving that default.
- A table whose shape depends on an Open decision waits for that decision.
- Each domain README lists its Open decisions and the code each one blocks.

| Chunk | Domain | Phase | Open decisions (blocks) |
| --- | --- | --- | --- |
| 1 | shared | 1 (users, devices, sessions, organizations, audit, outbox) | The shared-domain specification in 04 §8.0 (Phase 1 entry condition 5; Draft 0.1, not reviewed), which must meet CR-1 to CR-11; ADR-017 (first migration); DEC-31 |
| 2 | organization | 1 (profile, settings, branches); KYB and eligibility in 5 | U6, DEC-31; Phase 5: DEC-34, 35, 23, 28–30, N-series |
| 3 | commerce | Customer records built 24 Dec 2026 (V24: records, and a sale may name a customer, 25 Dec 2026); the catalogue is retail's (V4a, decided 18 Dec 2026) and so is stock (V4b, decided 19 Dec 2026) | V24 |
| 4 | workflow | 2 (minimum approvals for refunds and variances) | DEC-31, DEC-37, DEC-23; N1, N3 |
| 5 | retail | 1–4 (owns the catalogue: V4a, decided 18 Dec 2026) | V20, V29, V23, V25, V28, V17, DEC-37, U6; V3, V5 (Phase 4) |
| 6 | payments | 2 (`recorded_external`, after V25); 5 (providers) | V25; Phase 5: SM, V6–V19, C1, C2, C5, C6, N13 |
| 7 | finance | 5 (reports from read models before then) | V27; Phase 5: DEC-01, 18, 17; C3 |
| 8 | messaging | Deferred | DEC-32, 36 |
| 9 | notifications, support | Deferred | DEC-36 |

**Two gates remain** (Baseline §16.2 gates 2 and 3):
1. **Implementation acceptance:** the tests pass in CI and on staging against the real implementation.
2. **Verification:** someone other than the implementer reviews the evidence. Only then is an item marked Verified.

**Kept without change:**
- every migration is reviewed by a second engineer
- only `apps/migrate` applies migrations
- the API and worker refuse an unapplied, failed or changed migration

**The migration stream before production is V21 (Open).** Resettable until G5 is recommended. Until V21 is decided, the stream is strictly forward-only.

**Spikes (optional).**
- Throwaway code may answer questions only a build can answer, against a disposable database or a provider sandbox.
- Findings go to `docs/findings/` and are carried into the drafts, 05 or an ADR. Then the spike is deleted.
- `spikes/momo-sandbox/` is active, as Phase 5 input.

**Phase 1, POS core: the first build slice.**
- **Scope:**
  - business accounts, branches, users and roles
  - tills, devices and sessions
  - the minimum product catalogue (04 §8.4)
  - sales: completed only when fully paid, as checked by the server (V29)
  - sales created open, then tendered; voids of open sales, with a reason (CR-V20)
  - **cash only**: amounts received, applied and given as change are recorded separately
  - receipts and reprints
  - the team: invitations by phone that the invitee accepts, role changes, suspend, reinstate and remove (decided by Mwapsam 19 Dec 2026)
  - cash-up variance approval by an Owner or Manager other than the counter (DEC-37's safe default; decided 19 Dec 2026)
  - no customers, no split tenders, no non-cash tenders
- **Chunks:**
  - shared, organization and retail, and workflow for cash-up variance approval only (brought forward 19 Dec 2026)
  - the catalogue is retail's (V4a, decided 18 Dec 2026)
- **Entry conditions:** see "Phase 1 entry conditions" below.
- **Money rule:** no Scanpay-initiated or Scanpay-held money before G5. Merchants may pilot the POS with cash after G1 (V26), and Scanpay never touches that money.

### Phase 1 entry conditions

Phase 1 implementation starts only when conditions 1–7 are met, in this order. Conditions 3, 4 and 5 run side by side, and condition 5 must end consistent with 3 and 4; condition 8 holds for all build work. Meeting one condition never implies another. These eight conditions are the controlling checklist: a new one is added only if it is necessary for Phase 1 safety or correctness, never for a future-phase question. What each review checks, and the evidence that closes each condition, is in `docs/engineering/phase1-readiness-review-checklist.md` (Proposed).

| # | Condition | Owner | Evidence | Status |
| --- | --- | --- | --- | --- |
| 1 | 00 no longer conflicts with 01–06: its owner decides CR-00-01 (GD-2, the regulatory position, tender origins, the meaning of G0–G5, correction terms, the merchant pilot, GD-1), and 00 is updated | Mwapsam (product owner, owns 00) | Updated 00 version, recorded in the decision log; CR-00-01 decision table filled in (`docs/change-requests/2026-12-17-CR-00-01-pos-first.md`) | Met 17 Dec 2026: 00 v1.3 |
| 2 | Every external document in the §6 table "Changes needed outside this repo" has an accountable owner who has accepted the change it needs. The owner is a named person; where a team owns it, the team plus one named person accountable for it. A repo, department or role title alone doesn't count | Product owner | That table filled in for every row: owner's name, date of acceptance and where it's recorded (a decision log entry, or a reply or comment that can be linked), and a target date the owner has committed to (never a date filled in for them). Owners and target dates are recorded before Phase 1 is authorised; the client repos' API alignment itself is due before the first client integration against Phase 1 endpoints, not before Phase 1 starts | Owners named and accepted 17 Dec 2026 (Mwapsam owns every row). Open: the client repos and 03 row has no target date |
| 3 | DEC-31 decided: application roles and the permission for each Phase 1 command | Product + security | Decision log entry; the permission column of the Phase 1 endpoint list (05 §2) filled in | **Met 17 Dec 2026**: option B (Owner, Manager, Finance, Cashier, Viewer) decided by Mwapsam; 05 §2 permissions filled in. No security review yet |
| 4 | ADR-017 accepted: database roles, table ownership and grants, so RLS applies to the running services | Engineering lead + security | ADR status Accepted, with its review | **Accepted 17 Dec 2026** (option B, A1–A7 as recommended), decided directly by Mwapsam. The engineering-lead and security review is **not done**: the evidence is incomplete until it is |
| 5 | Shared-domain specification completed and reviewed. 04 holds a complete, internally consistent specification of the shared domain (scope in 04 §8.0: organizations, branches, users, role assignment, devices, sessions, audit, outbox, jobs, database security), meeting CR-1 to CR-11 (Baseline 2.0 §10.5). It uses DEC-31's roles and ADR-017's database roles rather than restating or contradicting them. This agrees the contract and architecture; it doesn't require every shared capability to be built before other work | Engineering lead, with security review | 04 §8.0 written; a review record naming the reviewers, including security, with the CR-1 to CR-11 check | Met for building (owner review only): Draft 0.1 written 17 Dec 2026 (04 §8.0). **Handling while solo (Mwapsam, 17 Dec 2026):** an owner review by Mwapsam, recorded as an owner review and not independent assurance, meets this condition for building; the independent review of 04 §8.0 and 05 §4 is a G1 exit criterion. **Owner review of 04 §8.0 and 05 §4 completed by Mwapsam, 17 Dec 2026** (not independent assurance; decision log). Findings R-04 to R-11 decided the same day (decision log). Preliminary findings R-01 to R-11 (three blocking) recorded for the reviewers in `docs/engineering/phase1-readiness-review-checklist.md` §4 |
| 6 | 01–06 reviewed as one set, after conditions 1–5, so the review sees the final 00, the decided roles and the shared specification | Product, engineering, finance, security | Review record naming the reviewers and the version of each document | Open |
| 7 | 01–06 explicitly accepted **and** Phase 1 explicitly authorised: two separate decisions, each recorded | Product owner | Two decision log entries | **Met by owner override, 17 Dec 2026** (Mwapsam), before conditions 3–6 were met. See the decision log. Conditions 3–6 and 8 stay Open and still gate the code that depends on them |
| 8 | Build discipline for every change: TDD (failing test first) and OPEN-CODE. **Migration review is a required approval, not an activity:** a change under `migrations/` merges only with an approving review from an engineer other than its author, enforced by branch protection on `main` and a code-owner rule for `migrations/`; `apps/migrate` applies only migrations from a build of reviewed `main`, never from a branch or a local change. **Temporary solo-development rule (Mwapsam, 17 Dec 2026), in force while Scanpay has one engineer and expiring at G1 at the latest:** while no second engineer exists, a migration may merge when all of these hold:
1. Mwapsam explicitly approves it (engineering approval).
2. A completed self-review checklist (`docs/engineering/migration-self-review.md`) accompanies it.
3. CI passes, including the PostgreSQL 17 tests under the real restricted roles.
4. Ownership, RLS, grants and tenant isolation are tested wherever the migration touches them.
5. It stays within the ADR-017 role architecture (no new roles, no grants outside it, no SUPERUSER or BYPASSRLS).
6. It is entered in the solo-migration register (`docs/engineering/solo-migration-register.md`) for independent review.

Engineering approval is not independent assurance. **Before G1** an independent PostgreSQL and security reviewer reviews every migration in the register and ADR-017, and every finding is resolved and verified before any real merchant is onboarded (G1 exit criterion). When a second engineer joins, the two-person rule applies again to every new migration. The rule expires at G1 and never becomes the permanent policy. **Decided by the product owner, 17 Dec 2026:** tests, linters and security checks are required checks that must pass; no direct pushes to `main`; AI tools never commit or push (a person does) | Engineering lead (Mwapsam while solo) | CI history; the ruleset and code-owner settings (`docs/engineering/branch-protection.md`), verified by its §4 checks; for each migration, the approving review (two-person rule) or, under the solo rule, the self-review checklist and the register entry; before G1, the independent review report | Rule applies from the first commit. **Solo rule in force** (supersedes the narrow timing waiver for `20261217000000`–`09`, which now merge under the solo rule like any other migration, with self-review, CI and a register entry). Independent review: not yet arranged; due before G1. Enforcement settings (`.github/CODEOWNERS`, ruleset) drafted, not yet applied |

**Decided separately:**
- **Each condition is its own decision.** 00's owner resolving GD-2 doesn't accept 01–06, and accepting 01–06 doesn't authorise Phase 1.
- **DEC-31 and ADR-017 are independent.** DEC-31 sets who may do what in the product, and the server checks it on every command. ADR-017 sets which PostgreSQL roles the services use and who owns the tables. Neither waits for the other.

**Not entry conditions:** these decisions block only part of Phase 1. Once conditions 1–7 are met, the work that doesn't need them starts.

| Decision | What waits for it | What doesn't wait |
| --- | --- | --- |
| V4a (who owns the catalogue): **decided 18 Dec 2026, retail** | Nothing now | — |
| U6 (branches) | Decided 23 Dec 2026; slice 1 built 24 Dec 2026 (branches and tills). The branch on sales, till sessions, reports and exports waits for its slices | Everything else |

Every other Open decision follows OPEN-CODE: its behaviour is either not built yet, or built with its safe default behind configuration and a test proving that default (§6).

### G0 checklist: POS core foundation

- [ ] Cargo workspace, CI (build, test, clippy, fmt, audit)
- [ ] Reproducible container: base images pinned by digest, crates by `Cargo.lock`, no unpinned packages; built and smoke-run by CI's `container` job
- [ ] Staging environment: TLS edge, PostgreSQL backups and point-in-time recovery, trace collector, on the confirmed host (ADR-008)
- [ ] Service roles and grants (ADR-017); RLS forced; the tenant-isolation suite runs as the real roles
- [ ] Per-domain command keys with stored refusals and error classes (05 §2, Organization 0.4 §3.8)
- [ ] Transactional outbox and Postgres job queue (job queue not applicable for G0: Mwapsam, 19 Dec 2026; `docs/engineering/g0-evidence.md`)
- [ ] Authentication, sessions, device registration, authorization policies, rate limiting (05 §4)
- [ ] Secret store, audit log, observability baseline
- [ ] Phase 1 API contract published, with contract tests in CI
- [ ] Sale, cash and receipt rules (04 §8.4) enforced in code and database, tests written first
- [ ] Baseline performance measurements (05 §6)

## 3. Phases and gates

Each phase delivers a complete, usable slice; dependencies point only backwards.

| Phase | Delivers | Exit gate | Depends on |
| --- | --- | --- | --- |
| 1 POS core | Phase 1 scope (§2A) | **G0**: end to end on staging, all tests passing, evidence reviewed | Phase 1 entry conditions 1–7 (§2A); V4a for the product tables only |
| 2 Retail operations | Inventory (V4b decided: retail), barcode lookup, returns, controlled cash refunds (three audited steps), cash-up and variances, reports, data export. Split tenders and recorded external tenders only after V25; customers only after V24 | **G1** | G0 |
| 3 POS reliability | Offline cash sales through the sync API (V17), duplicate protection with device-generated sale ids, provisional receipt references (V28), device management, audit trails (R9) | **G2** | G1; V17 and V28 decided before work starts |
| 4 Industry products | In order: Restaurant (V5), Fuel (V3, V31), Transit (V2). Each its own module and lifecycle inside `retail`, sharing tills, cash movements, tenders and receipts through documented contracts (04 §8.4) | **G3**: G3a Restaurant, G3b Fuel, G3c Transit | G1; Fuel also G2 (attendants lose connectivity at the pump; offline-dependent) |
| 5 Payment integrations | MTN, then Airtel, then Zamtel; the settlement model per provider (design notes) | **G4**: provider sandbox and simulated F1–F15 per provider. **G5**: production money | G1; V6, V7 or the provider equivalent before anything beyond sandbox |
| Deferred | Chat and payment cards, invoicing, status posts and Discover, voice and calls | Later gates, not yet scheduled | Their own decisions (01 §2) |
| ZRA track (parallel) | Eligibility, VSDC integration design, certification plan | Separate approval | Legal confirmation; ZRA engagement |

**Merchant pilot (V26, Proposed).**
- Real merchants may use the POS once G1 is passed. **The pilot is cash only** unless V25 has been decided.
- **Its aim:** to prove that businesses can run on Scanpay as their POS. Success measures include daily operational use, cash-up accuracy and owners using the reports.
- **Entry conditions:**
  - DEC-31 roles
  - a ZRA receipt position for the pilot merchants
  - a **tested** restore of a merchant's data
  - data-protection basics
  - the tenant-isolation tests passing with the real roles (ADR-017, R8)

## 4. Clean start and legacy retirement

Nothing is migrated: the new system starts with an empty ledger and fresh registrations, and the old system is shut down so it can no longer move money (00 §6).

1. **Now (Phase 0):** rotate or revoke every legacy credential (provider keys, database, deployment, backups).
2. **Phase 0:** list outstanding merchant balances and unresolved payments in the old system; finance agrees how each is settled outside the new ledger.
3. **Before production configuration readiness (00 §8):** disable the old system's payment initiation and revoke its provider credentials, so two systems never move money against the same provider account.
4. **Settle legacy obligations** with finance sign-off; nothing becomes an opening balance in the new ledger.
5. **Archive** old records read-only for the retention period counsel confirms.
6. **Communicate** to existing customers and merchants: re-register and re-verify in the new app.
7. **Decommission** old infrastructure once records are archived.

### Go-live and retirement criteria

- [ ] Every legacy credential rotated or revoked, with a record per credential
- [ ] Old payment initiation disabled and verified by a failed test attempt
- [ ] Legacy obligations settled or assigned, with finance sign-off
- [ ] Old records archived read-only
- [ ] Customer and merchant communication sent
- [ ] Support team briefed for go-live week

**Open:** retention period for archived legacy records (counsel), and how unsettled legacy obligations are handled if a merchant cannot be reached (finance).

## 5. Testing strategy and gate exit criteria

Tests are written first (TDD, mandatory): red → green → refactor. Requirement IDs go on acceptance and API tests. The financial invariants in 04 §3 are tested on every commit once Phase 5 code exists. Any failing test, clippy warning or formatting error blocks merge, and no test is skipped or ignored to get a green build.

### Test layers

| Layer | What it proves | Tooling (proposed) |
| --- | --- | --- |
| Unit | State transitions, money arithmetic, policy rules | `cargo test` |
| Property-based | Any sequence of requests, callbacks and enquiries leaves the ledger balanced with at most one success posting per intent | proptest |
| Concurrency | Parallel duplicate requests, duplicate callbacks and payout reservations never double-post or overdraw | Tokio tests against real PostgreSQL |
| Integration | Repositories and SQL against real PostgreSQL | Testcontainers / CI service |
| Provider simulation | Every row of the 02 §1 failure table: timeouts, declines, missing and duplicate callbacks, forged callbacks, enquiry still pending | Fake provider with scripted scenarios |
| MTN sandbox | Real request/response shapes | Staging, nightly |
| Contract | The server passes the published API contract (05 §2): schemas, refusal codes, idempotency, pagination, versioning | Contract tests written first, run in CI; schema diff |
| POS API | For every endpoint: success, each refusal code, idempotent retry, same key with a different body, cross-organization denial, permission denial; from Phase 4, product denial (`product_not_enabled`) | `cargo test` against real PostgreSQL with the real roles |
| Security | Cross-tenant access, auth bypass, rate limits, dependency audit; external pen test before pilot | Test suite + third party |
| Load | SLO targets at agreed multiple of pilot peak | k6 or similar |
| Chaos / recovery | Process kill mid-payment, DB failover, MTN outage | Staging drills |
| Pilot operations | Merchants run daily trading and cash-up on Scanpay (V26 measures) | Pilot reports |
| Reconciliation | Daily reconciliation produces zero unexplained breaks | Staging rehearsals |

### Gate exit criteria

Every criterion names the evidence a reviewer inspects and the person who accepts it; a gate passes only when every row is accepted.

**G0 POS core (Phase 1)**

| Criterion | Evidence artifact | Acceptance owner |
| --- | --- | --- |
| Every Phase 1 requirement proven by tests written first | Traceability rows with test names, all passing in CI and on staging | Engineering lead |
| Cross-tenant suite passes on every endpoint, as the real roles | Test report | Security owner |
| Sale completes only when the server finds it fully paid; cash received, applied and change recorded separately; underpayment refused | Sale-rule test report (04 §8.4) | Engineering lead + finance |
| Voids only before tender, with a reason; completed sales never edited | Test report | Engineering lead |
| Idempotent sale submission: same key returns the same result; same key with a different body is refused | Concurrency test report | Engineering lead |
| Receipt numbers organization-unique, server-issued; reprints recorded as events | Test report | Engineering lead |
| API contract published and passing | Contract test report | Engineering lead |
| No secrets in repo or logs; old secrets rotated | Scanner report + rotation record | Security owner |

Status (19 Dec 2026): the end-to-end staging run passed, accepted by Mwapsam (`docs/engineering/g0-staging-run-2026-12-19.md`). The evidence for each criterion, and its gaps, is collected in `docs/engineering/g0-evidence.md`. No criterion in this table is accepted yet, and G0 has not passed.

**G1 Retail operations (Phase 2); pilot may start after it**

| Criterion | Evidence artifact | Acceptance owner |
| --- | --- | --- |
| Returns, refund authorization and cash execution are separate, audited steps; refunds never exceed the refundable amount under concurrency | Concurrency test report | Finance |
| Cash-up records expected, counted and variance; variances and refunds approved per DEC-37 (R7) | Test report | Finance + operations |
| Reports served from read models; data export works | Test report | Product owner |
| Split tenders and recorded external tenders enabled only if V25 decided; customers only if V24 decided | Configuration record + tests | Product owner |
| Restore drill of a merchant's data passed | Drill record | Operations lead |
| Independent engineering and security review of the shared-domain specification (04 §8.0) and the transaction primitives (05 §4), with the CR-1 to CR-11 check; every finding resolved and verified. Until then condition 5 rests on an owner review only | Review record naming the reviewers | Product owner, on the reviewer's record |
| Independent PostgreSQL and security review of every migration in the solo-migration register and of ADR-017; every finding resolved and verified. Ends the solo-development rule for migrations (condition 8) | Review report; register with each finding closed | Product owner, on the reviewer's report |

**G2 POS reliability (Phase 3)** and **G3 industry products (Phase 4)**

| Criterion | Evidence artifact | Acceptance owner |
| --- | --- | --- |
| Offline sync: duplicate sale ids idempotent; conflicts handled per V17 (flag, review queue, never silently dropped) | Sync test report | Engineering lead |
| Provisional receipt references linked to final numbers (V28) | Test report | Engineering lead |
| Each industry module owns its tables, state machine and triggers, commands and refusal codes; it writes no other module's tables and reaches tills, cash movements, tenders and receipts only through their documented contracts; it extends no other product's lifecycle | Architecture review + E2E report | Engineering lead |
| Product boundary: every command of a product's module refuses an organization running another product (`product_not_enabled`), tested on every Phase 4 endpoint; Retail's Phase 1–3 tests pass unchanged | Test report | Engineering lead + security owner |
| Per product: lifecycle, refusal-code and reporting-contract tests, none depending on another product's tables | Test report | Engineering lead |
| Fuel (G3b): the price in force is snapshotted on each transaction and a later price change never alters it; both payment paths (vehicle, kiosk) and every failure row of 02 §6.9 tested; no `recorded_external` tender unless V25 is decided | Test report | Engineering lead + finance |

**G4 Payments foundation (Phase 5): deterministic integrity proof, simulated provider first**

Phase 5 only. Proven against the simulated provider, then per provider sandbox. Design input: `docs/findings/2026-12-15-payment-settlement-design-notes.md`.

| Criterion | Evidence artifact | Acceptance owner |
| --- | --- | --- |
| I1–I11 enforced in schema and code (00 §5) | Schema diff + passing property and concurrency test reports in CI | Engineering lead |
| F1–F15 handled against the simulated provider, including ambiguous dispatch (F13) | Scenario test report, one test per row | Engineering lead |
| Crash at C1–C5 recovers correctly (00 §3) | Failure-injection test report | Engineering lead + finance |
| Idempotency under concurrent duplicates (create, payout, refund) | Concurrency test report | Engineering lead |
| No secrets in repo or logs; old secrets rotated | Scanner report + rotation record | Security owner |
| Cross-tenant authorization suite passes | Test report covering every endpoint | Security owner |
| Ledger-invariant alerts fire in staging | Alert test record | Operations lead |
| Service roles cannot bypass ledger rules (direct update, delete, unbalanced posting, duplicate effect, illegal transition) | Adversarial test report run as scanpay\_app and scanpay\_worker | Security owner + engineering lead |
| No double refund, double payout or overspend under concurrency | Concurrency test report for reservation functions | Finance |
| Evidence is never rewritten; conflicts open cases | Replay, forgery, duplicate and conflict test report | Engineering lead |
| Accounting model approved | Signed posting examples for every lifecycle step (00 §5) | Finance |

**G4 MTN (Phase 5): integration readiness (not authorization to transact; 00 §8)**

Proven against the MTN sandbox; still no Scanpay-initiated or Scanpay-held money before G5.

| Criterion | Evidence artifact | Acceptance owner |
| --- | --- | --- |
| MTN Zambia contract confirmed in writing | Signed-off integration notes | Product owner |
| MTN capability matrix confirmed; F1–F15 against MTN sandbox, or documented compensating controls | Adapter certification report (05 §3) | Engineering lead |
| Collections, payouts and refunds end to end | Staging run log with ledger and statement match | Finance |
| Reconciliation daily with zero unexplained breaks over an agreed period | Reconciliation reports | Finance |
| Every payment state is exposed in the API contract with its status vocabulary (client screens: client repos) | Contract review | Engineering lead |
| KYC workflow used on real test applications | Review log | Operations lead |
| Load test meets SLOs set in G0 | Load test report | Engineering lead |
| Usability sessions done; critical findings fixed | Findings log with fixes | Product owner |
| Provider-backed tender: pending and timeout, verify, receipt, posting, duplicate and late answers | Baseline 2.0 tests PAY-01–PAY-16, FIN-01–FIN-03, EV-03–EV-05 in CI and on staging against the MTN sandbox | Engineering lead + finance |
| Team, approvals and collection controls behave as specified | Organization ORG-01–ORG-70 and Workflow WF-01–WF-43 reports, including real-PostgreSQL concurrency tests | Engineering lead + security owner |
| Collection fails closed with no eligibility decision or no limit policy | ORG-24, ORG-57, PAY-16 reports | Compliance owner |

**G4 each additional provider (Airtel, Zamtel, card), Phase 5**

| Criterion | Evidence artifact | Acceptance owner |
| --- | --- | --- |
| Provider contract and agreement confirmed, settlement model declared (V12 for Zamtel; V18 for Airtel) | Signed-off integration notes | Product owner |
| Adapter certification (05 §3) passed | Certification report | Engineering lead |
| Reconciliation proven for that provider | Reconciliation reports | Finance |
| Card data scope confirmed (cards only) | Partner attestation and scope note | Security owner |

**Deferred areas (when scheduled)**

| Criterion | Evidence artifact | Acceptance owner |
| --- | --- | --- |
| Domain flows in 02 §3 pass end to end | E2E test report | Engineering lead |
| Notifications and messages never change financial state | Test report | Engineering lead |
| Invoice status changes only from committed payment events | Test report | Finance |
| Media cost estimated and approved; call quality measured in beta | Cost model + beta metrics | Product owner |

**G5 Production money (Phase 5)**

| Criterion | Evidence artifact | Acceptance owner |
| --- | --- | --- |
| Written legal confirmation of the arrangement (V6) | Legal opinion | Compliance owner |
| Provider approval in writing (V7 for MTN; equivalents per provider) and production access | Signed approval + integration notes | Product owner |
| Each legal or provider condition mapped to a control and tested | Conditions-to-controls matrix with test references | Compliance owner + engineering lead |
| Held-funds controls in place if `scanpay_held` (V14) | Control test record | Finance |
| Scope, limits and success targets agreed | Plan with measurement windows, data sources and owners | Product owner |
| Every included feature complete and supportable end to end | Gate records for each included feature | Product owner |
| Dashboards, alerts and on-call live in production | Runbook + alert test record | Operations lead |
| Restore drill passed; runbooks rehearsed | Drill records | Operations lead |
| External penetration test; high and critical findings fixed | Pen-test report + fix evidence | Security owner |
| Support trained; dispute and complaints process tested | Training and test records | Operations lead |
| Initiation switch turned on for the approved cohort only, after every row above is accepted | Audit-log entry with two named approvers (00 §8) | Product owner + compliance owner |
| Termination runbook rehearsed (MTN 30 days, Zamtel 2 months) | Tabletop record | Operations lead |

### Requirements traceability (maintained at every gate)

| Requirement group (01) | Flow (02) | API contract (05) | Schema (04) | Control (05) | Test | Gate | Evidence level |
| --- | --- | --- | --- | --- | --- | --- | --- |
| POS-01–POS-05, POS-06–POS-20 (Phase 1–2) | §6 | §2 | §8.4 | §2, §4 | Phase 1 rows: `docs/engineering/g0-evidence.md`; Phase 2: RET suites, `pos_*` acceptance tests (named at backlog refinement, written first) | G0–G1 | Phase 1: locally tested, staging run passed; Phase 2: Designed |
| POS-21–POS-24 (Phase 3) | §6 | §2 | §8.4 | §2 | Sync suites | G2 | Designed |
| POS-26 and the Phase 4 products: Restaurant, Fuel, Transit (Proposed; V1 amended 17 Dec 2026) | §6.9 | §2 | §8.4 | §2 | Per-product lifecycle, refusal-code and `product_not_enabled` suites | G3a–G3c | Designed |
| USR, TEAM (Phase 1) | §2, §5 | §2 | §2, Organization 0.4 | §4 | `docs/engineering/g0-evidence.md` | G0 | Locally tested, staging run passed; USR-04 and TEAM-07 not built |
| PAY-01–PAY-17, PMT-01–PMT-05, PAY-30–PAY-39 (Phase 5) | §1 | §3 | §3, §8 payments | §2–3 | 00 §4–5 suites, adapter certification | G4–G5 | Designed |
| LED-01–LED-07 (Phase 5; V27) | §1, §4 | — | §3 | §3, §6 | Invariant suites I1–I11 | G4 | Designed |
| USR-01–USR-06 | §2 | §2 | §2 | §4 | `docs/engineering/g0-evidence.md` | G0 (USR-06: G1) | USR-01–03 and 05 locally tested; USR-04 not built; USR-06 Designed |
| KYC-01–KYC-06, ELG (Phase 5) | §2 | §2 | §2, Organization 0.4 | §4 | KYC and ORG suites | G4 | Designed |
| NOT-01–NOT-05 | §3 | §2 | §4 | §6 | Outbox and delivery tests | When scheduled | Designed |
| REG-01–REG-05 (Phase 5) | §1 | §2 | §5 | §4 | Limit and consent tests | G5 | Designed |
| CON, INV, MSG, CNV, STS, SUP (deferred) | §3 | §2 | §4, §8 | §5, §7 | Domain E2E tests | Deferred | Designed |
| APR (minimum for refunds and variances) | §5 | §2 | Workflow 0.3 | §7 | WF suites | G1 | Designed |
| RFD, REC (provider-backed: Phase 5) | §4, §6 | §2 | §8 payments, finance | §3, §7 | PAY-30, FIN suites, T09, T14 | G4 | Designed |

Acceptance criteria and test names per individual requirement are added to this table as each phase's backlog is refined; a requirement without them cannot close its gate. Evidence level moves from Designed to Simulated, Sandbox or Production-approved only when the named tests pass in CI.

### POS API failure matrix (Phases 1–3; tests written first)

Each row runs against real PostgreSQL with the real roles.

| ID | Scenario | Required behaviour |
| --- | --- | --- |
| P01 | Same sale submitted twice (same sale id, same body) | One sale; the second call returns the stored result |
| P02 | Same sale id, different body | Refused (`idempotency_conflict`); the original is unchanged |
| P03 | Client total or change doesn't match the server's computation | Refused; nothing recorded |
| P04 | Cash underpayment in Phase 1 | Refused; nothing recorded |
| P05 | Void after a tender | Refused (`sale_has_tender`); the sale is unchanged and audited |
| P06 | Two refunds race on one return | Executed refunds never exceed the refundable amount |
| P07 | Refund approved by its own requester | Refused (R7) |
| P08 | Cash-up variance above threshold without approval | Session can't close |
| P09 | Cross-organization read or write, including a body naming another organization | Denied; the organization comes from the session |
| P10 | Unregistered or revoked device, closed session, or cashier without permission | Refused (for a revoked device the unsynced offline sales are not recovered automatically; decided 26 Dec 2026) |
| P11 | Offline sync replays the same sales | Idempotent; no duplicates |
| P12 | Offline sale with a changed price, deactivated product or excessive age | Per V17: accepted and flagged, or held for review; never silently dropped |
| P13 | Rate limit exceeded | Refused with retry guidance; no partial effect (built 19 Dec 2026 for requests with a bearer or cashier token: `p13_a_refused_request_has_no_effect`) |
| P14 | Connection lost mid-command | Outcome checked by command key; never assumed rolled back |
| P15 | Tender and void race on one open sale (CR-V20) | Exactly one succeeds; the other is refused and stored on its command key |
| P16 | Tender on a voided sale | Refused (`sale_not_open`); no tender, no cash movement |
| P17 | Retry of create, tender or void with the same key | Stored result; no duplicate sale, tender or cash movement |
| P18 | Tender after a price change | Checked against the payable amount stored at creation |
| P19 | Till session close with open sales | Refused (`open_sales_remain`); nothing voided automatically |
| P20 | Till session close races a new sale on that session | One order wins: the sale is created and the close refused (`open_sales_remain`), or the close succeeds and the create is refused (`session_closed`); never a sale on a closed session |
| P21 | Concurrent completions on one till, and a completion that fails | Distinct receipt numbers; a failed completion consumes no number (04 §8.4, Locks and receipt numbers) |

### Minimum failure-test matrix for payments (Phase 5; required before financial-path approval)

Each row's test record states its ID, initial conditions, injected failure, expected database state, expected ledger effect, expected customer-visible state and evidence artifact. Rows involving the database, concurrency, roles or transactions run against real PostgreSQL with the real service roles.

| ID | Scenario | Required behaviour |
| --- | --- | --- |
| T01 | Concurrent duplicate create requests | One operation; at most one financial effect |
| T02 | Same key, changed amount or destination | Mismatch rejected; no second operation |
| T03 | Provider accepts, response lost | Stays uncertain; recovered by the provider's verified rule |
| T04 | Worker crash before, during, after dispatch (C1–C2) | No blind new provider operation; no false failure |
| T05 | Query returns pending or not found | No posting and no terminal failure from that result alone |
| T06 | Duplicate, delayed, conflicting callbacks | Deduplicated, evidence kept, no duplicate posting |
| T07 | Later source contradicts applied evidence | Both kept; case opened; no silent rewrite |
| T08 | DB failure after evidence stored, before T4 (C5) | Evidence recoverable; effect wholly committed or not at all |
| T09 | Two refunds race on one payment | Completed + reserved never exceeds refundable amount |
| T10 | Two payouts race on one balance | Reservations never exceed approved available amount |
| T11 | Lease expires while original worker continues | Stale writes rejected by fencing token and state checks |
| T12 | App disconnects after initiation | Resume fetches the existing operation; never auto-creates another |
| T13 | Cross-tenant access, including altered session context and forged actor | Denied |
| T14 | Statement missing, duplicated, late or mismatched | Reconciliation exception with documented resolution |
| T15 | Backup restore or database failover | Authoritative state, pending work and evidence recovered; no duplicate effects |

## 6. Team, risks, decisions and cross-references

### Roles needed (headcount to be set after Phase 0)

| Role | Focus |
| --- | --- |
| Product owner | Scope, gate approvals, pilot targets |
| Engineering lead / architect | ADRs, ledger and payment design, code review |
| Rust backend engineers | Domain modules, provider adapter, workers |
| Client engineers (separate repos) | Cashier and business apps consuming the API contract |
| Designer (client repos) | Cashier UX and usability testing |
| QA / test engineer | Provider simulation, regression, load |
| Operations / support lead | Ops console requirements, runbooks, pilot support |
| Legal / compliance (part-time or advisor) | V6 legal confirmation before Phase 5 goes beyond sandbox, ZRA, KYC rules, privacy |
| Finance | Reconciliation sign-off, settlement model |
| Independent architecture reviewer | Consistency and security review of each design before build; verification of evidence (gate 3) |

### Delivery risks

| Risk | Effect | Mitigation |
| --- | --- | --- |
| Rust experience on the team is limited | Slower G0 | Pairing, early spike, external review of ledger code |
| MTN production access or terms delayed | Phase 5 slips; Phases 1–4 unaffected | Provider-agnostic POS (V22); partner requests sent in Phase 0 |
| Legacy obligations unsettled at go-live | Merchant disputes; two systems moving money | List and settle in Phase 0; disable old payment initiation before go-live |
| Scope pressure to open later gates early | Integrity risk | Gate rule in 01 §6; flags off until exit criteria pass |
| Regulatory requirements broader than expected | Phase 5 rework | V6 requested in Phase 0; Phases 1–4 move no money |
| Building before decisions settle (no freeze gate) | Rework, especially of forward-only migrations | OPEN-CODE, V21, second-engineer migration review |
| Pilot merchants need ZRA Smart Invoice receipts | Pilot blocked or narrowed | ZRA position before the pilot (V26) |
| Additional providers harder to access than MTN | Phase 5 sub-gates slip | Sub-gates independent of each other; aggregator option evaluated in parallel |

### Decision log (to maintain)

| Date | Decision | Made by | Reference |
| --- | --- | --- | --- |
| 2026-10-18 | Full scope, payments first, Rust backend, payment integrity as first gate | Product leadership | 01 |
| 2026-10-18 | GD-1: multi-provider platform; MTN first, then Airtel Money, Zamtel Kwacha, cards | Product leadership | 00 |
| 2026-10-18 | GD-2: pilot intended within the BoZ Regulatory Sandbox, subject to acceptance | Product leadership | 00 |
| 2026-10-18 | GD-3: greenfield rebuild; old code and data discarded, not migrated | Product leadership | 00 |
| 2026-10-18 | GD-4: React Native with Expo; Infratel Zambia hosting (subject to confirmation) | Product leadership | 00, 05 |
| 2026-10-21 | Architecture work starts before full UI sign-off; Android render and accessibility passes run in parallel | Product owner | Baseline 1.0 |
| 2026-10-21 | Point of sale and status updates are in scope | Product owner | 01 §2 |
| 2026-10-21 | PostgreSQL self-managed by Scanpay | Product owner | 05 ADR-013 |
| 2026-12-15 | V1: POS-first, one unified platform; retail, then restaurants, fuel, transport. Replaces payments-first (supersedes the 2026-10-18 "payments first" entry) | Product owner | 01 v1.3 |
| 2026-12-15 | V22: provider-agnostic; payments are Phase 5; no POS feature depends on a provider | Product owner | 01 v1.3 |
| 2026-12-15 | BoZ licence and BoZ sandbox removed as product requirements (supersedes GD-2 here; 00 owner to update) | Product owner | 01 v1.3 |
| 2026-12-15 | Freeze process removed; OPEN-CODE proposed in its place | Product owner | §2A |
| 2026-12-15 | SM and DEC-18 decided as intended Phase 5 design (MTN `scanpay_held`, not operational before V6 + V7) | Product owner | Design notes |
| 2026-12-17 | This repo is the backend only; TDD mandatory; SOLID and KISS always applied | Product owner | CLAUDE.md, 05 §1 |
| 2026-12-17 | Phase 1 entry conditions set: 00 updated (CR-00-01), external owners named, DEC-31 and ADR-017 decided in parallel, 01–06 reviewed as a set, then specs accepted and Phase 1 authorised as separate decisions. V4a stays scoped to the product tables | Mwapsam (product owner) | §2A |
| 2026-12-17 | CR-00-01 decided: C1–C6 accepted; GD-1 amended to POS first with multi-provider payments in Phase 5 (C8). Changes laid in 00 as suggestions for v1.3 | Mwapsam (product owner) | CR-00-01; 00 |
| 2026-12-17 | Baseline R2 means one provider-backed tender per sale; recorded tenders are not limited by R2 (CR-00-01 C7) | Mwapsam (product owner) | CR-00-01 |
| 2026-12-17 | Mwapsam owns every external document in §6 (Baseline 2.0, Shared 0.7, Organization 0.4, Workflow 0.3, the client repos and 03) and accepts the change each needs | Mwapsam (product owner) | §6 |
| 2026-12-17 | Baseline 2.0, Organization 0.4 and Workflow 0.3 updated: freeze process replaced by OPEN-CODE; Baseline marked POS-first, with its payment slice and electronic-tender retail behaviour as Phase 5 input; Baseline R2 reads one provider-backed tender per sale | Mwapsam (product owner) | §6 |
| 2026-12-17 | Shared draft 0.7 superseded by the repo specs; no copy of its text exists. The shared domain is to be specified in 04 and must meet CR-1 to CR-11 (Baseline 2.0 §10.5); until then the shared tables are not built | Mwapsam (product owner) | §6; 04 |
| 2026-12-17 | 00 v1.3 accepted: CR-00-01 applied to 00 (GD-1 amended, GD-2 superseded, regulatory position, §2.10 POS tenders, cash refunds and correction terms, gate meanings, merchant pilot). Phase 1 entry condition 1 met | Mwapsam (product owner) | 00 v1.3 |
| 2026-12-17 | Shared-domain specification Draft 0.1 written (04 §8.0), Proposed and not reviewed. ADR-018, ADR-019, D-09, D-10 and D-12 added to the open-decision register as Proposed directions, not decisions | Drafted at Mwapsam's request; no decision made | 04 §8.0; register |
| 2026-12-17 | Condition 8 enforcement: tests, linters and security checks (dependency advisories and secret scanning) are required checks; no direct pushes to `main`; AI tools never commit or push to GitHub | Mwapsam (product owner) | §2A condition 8; `docs/engineering/branch-protection.md` |
| 2026-12-17 | Shared-domain specification added as Phase 1 entry condition 5 (engineering lead, with security review); the later conditions renumber to 6–8. Superseding Shared 0.7 removed the old dependency but doesn't resolve it: the shared dependency stays Open until 04 §8.0 is written, meets CR-1 to CR-11 and is reviewed. Client API alignment is due before the first client integration; owners and target dates before Phase 1 is authorised | Mwapsam (product owner) | §2A; §6 |
| 2026-12-17 | Supersession note for Shared 0.7 applied to Baseline 2.0 §10.5, Organization 0.4 §2 and Workflow 0.3: CR-1 to CR-11 apply to the shared-domain specification in 04 §8.0 | Mwapsam (product owner) | §6 |
| 2026-12-17 | **01–06 accepted and Phase 1 authorised, as two decisions, by owner override** while entry conditions 3–6 (DEC-31, ADR-017, shared-spec review, 01–06 review) and condition 8 enforcement were still Open. The override authorises building; it does not decide those items. OPEN-CODE still applies: roles, permissions, tables, migrations and endpoints that depend on DEC-31, ADR-017, 04 §8.0 (findings R-01 to R-03) or V4a wait for them. Work starts with retail's pure domain logic (no I/O), test first. Risk accepted: rework if the reviews change the specs | Mwapsam |
| 2026-12-17 | **ADR-017 accepted** (option B; A1 PostgreSQL 17; A2 `shared_auth` lookup functions for R-02; A3 `shared_dispatcher` and `shared_job_runner` with column-level progress updates for R-03; A4 reads under the producer role, read-only; A5 roles created outside migrations; A6 one login per binary; A7 `scanpay_ops_read` when needed) and **DEC-31 decided** (five fixed roles: Owner, Manager, Finance, Cashier, Viewer; the Phase 1 permission matrix; voids by Owner and Manager, Cashier own sales only; first Owner acts alone until a second member exists; platform admin is the only Phase 1 staff role). All as recommended in `docs/decisions/2026-12-17-ADR-017-DEC-31-options.md`. Decided directly by the product owner; the engineering-lead and security review of ADR-017 is still owed | Mwapsam | §2A conditions 3 and 4 |
| 2026-12-17 | *(Superseded later the same day by the solo-development rule below.)* **Condition 8 timing waived for ten migrations only** (`20261217000000`–`20261217000009`, one empty schema per domain), which were written before migration review was enforced. Condition 8 is not revised and applies in full to every later migration. These ten still need an independent second-engineer review, with findings recorded, before they merge; the waiver doesn't count as that review | Mwapsam | §2A condition 8 |
| 2026-12-17 | **No second engineer and no reviewer currently** (stated by the product owner). Until one is named: no migration can merge under condition 8, the ten schema migrations stay unmerged, and the engineering-lead and security review of ADR-017 has no one to do it. Recorded as a fact, not a decision; how to proceed is an open owner decision | Mwapsam | §2A conditions 4 and 8 |
| 2026-12-17 | **V1 amended** (partly supersedes the 2026-12-15 V1 entry): one platform, four products (Retail, Restaurant, Fuel, Transit); one product per organization, set at onboarding, branches inherit it; each product's lifecycle is an independently bounded module inside `retail` (ten-domain rule unchanged); Phase 4 order Restaurant, Fuel, Transit; Fuel is attendant-driven with payment at the vehicle or the kiosk, forecourt integration deferred. V30 and V31 added as Open. The amended 01, 02, 04, 05 and 06 text is Proposed until the 01–06 review. This authorises no Phase 4 implementation, no migration and no change to Phase 1: `retail`'s `sale.rs` stays the Retail lifecycle only | Mwapsam (product owner) | 01 §1, §2, §3.16, §6, §9; 02 §6.9; 04 §8.4; 05 §1, §2 |
| 2026-12-17 | **Condition 8 revised: temporary solo-development rule for migrations**, expiring at G1 at the latest. While there is one engineer, a migration merges with Mwapsam's explicit approval, a self-review checklist, green CI including real-role PostgreSQL 17 tests, tests for ownership, RLS, grants and isolation where applicable, no departure from ADR-017, and an entry in the solo-migration register. An independent PostgreSQL and security review of the register and ADR-017, with all findings resolved and verified, is a G1 exit criterion, before any real merchant. Engineering approval is not independent assurance. **Supersedes the narrow timing waiver** recorded earlier the same day; the ten schema migrations follow the solo rule | Mwapsam | §2A condition 8; §3 G1 |
| 2026-12-17 | **Condition 5 while solo:** Mwapsam reviews 04 §8.0 and 05 §4 as an owner review, recorded as such and not as independent assurance; the shared tables may be built after it. Condition 8's solo rule does not waive condition 5. An independent engineering and security review of 04 §8.0 and 05 §4 is a G1 exit criterion | Mwapsam | §2A condition 5; §3 G1 |
| 2026-12-17 | **Owner review of 04 §8.0 and 05 §4 completed** by Mwapsam, covering the retail locks and receipt numbers added to 04 §8.4 the same day. Recorded as an owner review, not independent assurance; condition 5 is met for building, and the shared tables may now be built. No findings beyond R-01 to R-11 were recorded. The independent review stays a G1 exit criterion | Mwapsam | §2A condition 5 |
| 2026-12-17 | **Context-reset fix** asked for by Mwapsam: migration `20261217000013` makes every shared policy and `organization_v1` read `app.organization_id` and `app.user_id` through `nullif(…, '')`, so on a pooled connection whose context was reset a query matches nothing instead of raising `22P02` (05 TX-5). No access rule changes; `20261217000010` and `20261217000011` stay as approved. Its self-review was approved by Mwapsam the same day; it merges once CI passes on the pull request | Mwapsam | 05 TX-5 |
| 2026-12-17 | **Sign-in endpoints started**, scoped by Mwapsam: enrollment (OTP request and verify, device key registered, session issued) and refresh rotation. Chosen the same day: a `CodeSender` port with no real sender until the SMS vendor and channel are chosen (a fixed code only in `local`), ECDSA P-256 device keys, and the 05 §4 values as Proposed (OTP 5 min, 5 attempts, 60 s cooldown, 5 per hour; access 15 min; refresh 30 days; per-address limits at the edge). Migration `20261217000014` adds the per-phone limits; its self-review was approved by Mwapsam the same day, and it merges once CI passes on the pull request | Mwapsam | 05 §4 |
| 2026-12-18 | **`POST /v1/organizations` built**, asked for by Mwapsam: the HTTP endpoint for `create_organization` (05 §2 table). Refusal codes Proposed. The command runner now takes a handler returning a boxed `Send` future (`HandlerFuture`), since stable Rust can't require an async closure's future to be `Send` and every HTTP handler must be; handlers own their inputs. No migration | Mwapsam | 05 §2, §4 |
| 2026-12-18 | **organization memberships built**, asked for by Mwapsam, test first: migration `20261218000000` (self-review approved by Mwapsam 18 Dec 2026; merges once CI passes on the pull request) and `activate_founding_membership`, a system command keyed by the `organization.created` event id, on a new runner `CommandTx::run_system`. Decided the same day by Mwapsam: scope (tables, view and founding command; invitations, delegable grants and `branch_scope` wait), permission codes naming DEC-31's matrix (Proposed, 05 §2), roles keyed by text code (departs from Organization 0.4 §3.5). The worker that delivers the event is not built, so a new organization still has no Owner until it is | Mwapsam | 04 §1, 05 §2, §4 |
| 2026-12-18 | **Member command authorization built** (`CommandTx::run_member`), asked for by Mwapsam, test first. Decided by Mwapsam: a suspended member is refused `membership_inactive` (05 TX-5 governs; Organization 0.4's ORG-04 "not found" is to be updated by its owner); a session with no organization gets `403 organization_not_selected`; a permission that requires step-up is refused `step_up_required` until CR-5 exists; organization's own producer may read `member_permissions_v1` (migration `20261218000002`, self-review approved by Mwapsam 18 Dec 2026; merges once CI passes on the pull request). Sensitive commands' authorization refusals are audited without a key (R-05) | Mwapsam | 05 §4 TX-5, TX-8 |
| 2026-12-18 | **`select_organization` built** with `POST /v1/sessions/organization`, asked for by Mwapsam, test first. Decided by Mwapsam: no idempotency key (a stored key can't replay tokens without storing them); the new session joins the caller's family with its expiry and the calling session stays live, so a retry only issues another session; a non-member and an unknown organization both get `not_permitted`. `AuthTx::enter_organization` lets the sign-in transaction read `organization.member_permissions_v1` for the chosen organization. No migration. 05 §2 corrected (it listed a key) | Mwapsam | 04 §8.0.4, 05 §2 |
| 2026-12-18 | **Worker outbox dispatcher built**, asked for by Mwapsam, test first: the worker delivers due outbox events to in-process consumers and the first consumer, organization's `organization.created` → founding Owner, is registered, so a new organization gets its Owner. Decided the same day by Mwapsam: in-process dispatcher, one event at a time, published once every consumer has it; deduplication by the consumer's command key (`processed_events` deferred until a consumer has no command); `next_attempt_at` with Proposed backoff (1 s doubling, 10 attempts, then dead-lettered; malformed events at once). Migration `20261218000001` (self-review approved by Mwapsam 18 Dec 2026, merges once CI passes on the pull request) | Mwapsam | 04 §8.0.6 |
| 2026-12-18 | **Sign-in codes by SMS through Africa's Talking**, chosen by Mwapsam (owner supplied a sandbox key, and asked for an easy switch to live on deployment). Built test first: `crates/infra/sms` and the API's `SmsCodeSender`; `AFRICAS_TALKING_USERNAME` picks sandbox (`sandbox`) or a live app, so going live is configuration only; the sandbox is refused in production and Africa's Talking together with `AUTH_LOCAL_OTP_CODE`. A send succeeds only on the recipient's `statusCode` 100–102 (the sandbox returns HTTP 201 for an invalid number). Still Open: the data-protection position on sending phone numbers to Africa's Talking before real users, and whether WhatsApp is ever added (02). | Mwapsam (owner) | 05 §4, `docs/api/README.md` |
| 2026-12-18 | **V4a decided: the product catalogue is retail's**, by Mwapsam (Engineering lead + product, acting solo). Products live in the `retail` schema next to sales, so pricing a sale line reads them in the same transaction; Restaurant menus and Fuel products are retail modules too, so all four products share one catalogue. If invoicing (commerce, deferred) needs products, retail publishes a contract view then. commerce keeps customers (V24) and invoices. Also chosen the same day, as safe defaults and not decisions: **U6** stays Open (no branch table; tills belong to the organization; `branch_ref` nullable) and **ADR-018** stays Open (a cashier signs in with their own credential; no PIN). Phase 1 continues one slice per turn, each migration approved before it is applied. First slice: **tills** (`20261218000003`, self-review approved by Mwapsam 18 Dec 2026), `create_till` and `POST`/`GET /v1/tills`, built test first; `ReadTx::begin_member` added for reads authorized like member commands. Proposed: till code 1–8 upper-case letters or digits, name 1–80 characters, the list bounded at 500 unpaged |
| 2026-12-18 | **Device enrollment built** (Phase 1 slice 2), asked for by Mwapsam, test first. Decided by Mwapsam the same day: enrollment failures are counted in the database per HMAC of the client address (the TCP peer; `X-Forwarded-For` only from `API_TRUSTED_PROXY`, off by default); a till may have many devices, a public key binds once; the terminal proves its key by signing the code; codes are HMACs under `AUTH_HASH_KEY`. Migrations `20261218000004` (`retail.till_v1`, for shared) and `20261218000005` (devices, codes, failures, `shared.enroll_device`), self-reviews approved by Mwapsam 18 Dec 2026 (merge once CI passes on the pull request). Endpoints `POST /v1/device-enrollment-codes`, `POST`/`GET /v1/devices`, `DELETE /v1/devices/{id}`. Proposed: codes last 10 minutes; 10 failures per address per 10 minutes; the status codes. ADR-018 stays Open (no PIN) |
| 2026-12-18 | **Till and cashier sessions built** (Phase 1 slice 3), asked for by Mwapsam, test first. Decided by Mwapsam the same day: the cashier signs in with their own token and the terminal signs a server challenge, and the session gets its own cashier token (ADR-018 stays Open: no PIN); a cashier session lasts 12 hours or until 2 idle hours (Proposed values); a count with a variance holds the till session in `counting` until variance approval exists (DEC-37 safe default); while a till session is open, an Owner or Manager may take over to count and close it (Proposed addition to R-10). Migrations `20261218000006` (retail till sessions, counts, cash movements, `till_session_v1`) and `20261218000007` (cashier sessions, `shared.cashier_by_token`, `cashier_session_v1`), self-reviews approved by Mwapsam 18 Dec 2026, merge once CI passes on the pull request. Endpoints `POST /v1/devices/{id}/challenges`, `POST /v1/cashier-sessions`, `DELETE /v1/cashier-sessions/current`, `POST /v1/tills/{id}/sessions`, `POST /v1/till-sessions/{id}/close`, `GET /v1/till-sessions/current`. POS authorization in `scanpay-tx` (`run_pos`) |
| 2026-12-18 | **Product catalogue built** (Phase 1 slice 4), asked for by Mwapsam, test first. Decided by Mwapsam the same day: products are created, listed and updated (name, price, SKU, barcode, active flag) with the version last read, never deleted; a price is 1 to 100,000,000 ngwee (K0.01 to K1,000,000); a SKU and a barcode are each unique within the organization, inactive products included; every price change is kept with who made it; a till terminal reads the catalogue with its cashier token. Migration `20261218000008`, self-review approved by Mwapsam 18 Dec 2026, merges once CI passes on the pull request. The name, SKU and barcode formats and the page size are Proposed. Also fixed: two OpenAPI values that broke YAML parsing (Swagger UI showed only a parser error), now caught by a test. |
| 2026-12-18 | **Receipts and reprints built** (Phase 1 slice 6, the last of Phase 1's POS slices), asked for by Mwapsam, test first: read a receipt, record a reprint, list sales. Decided by Mwapsam the same day: reprints only at a till terminal, by whoever may read the receipt and holds `receipt.reprint`; each reprint numbered per receipt ("REPRINT 2"); receipts read as sales are (05's endpoint row corrected); the sales list returns summaries, newest first. Migration `20261218000010`, self-review approved by Mwapsam 18 Dec 2026; merges once CI passes on the pull request. Proposed: page sizes 50 and 200; `not_permitted` on a reprint the caller may not read. Phase 1's remaining work is not built by this: branches (U6), variance approval, ending cashier sessions on a membership change, and G0's end-to-end proof on staging. | Mwapsam (owner) | `docs/engineering/migration-self-review.md` (`20261218000010`) |
| 2026-12-19 | **Phase 1's remaining items built**, asked for by Mwapsam ("complete all remaining phase 1 items"), test first, with every recommended option chosen the same day: (1) **the team**: an Owner, or a Manager for a Cashier or Viewer, invites a phone with a role; the membership is active only once the invitee signs in and accepts; role changes, suspend, reinstate and remove, each audited; (2) **cashier sessions**: an Owner or Manager lists and revokes them (`till.manage`), and a membership change that takes tills away ends the member's sessions; (3) **variance approval**: a minimal workflow approval request, decided by an Owner or Manager who isn't the counter (R7, except while the organization has a single member), with a reason; the approval closes the session only if the approved count is still its latest; DEC-37 stays at "every variance"; (4) **U6 stays Open**: no branches, receipts keep `B01`. Recorded deviation: sessions end through organization's membership events and a shared consumer, not in the same transaction (that would need a definer function and an ADR); POS requests are refused at once regardless. Proposed: invitations last 7 days; `approval_required` for Owner and Finance once there is a second member (the second Owner's approval isn't built); lists at most 500. Migrations `20261219000000`–`0004`, self-reviews approved by Mwapsam 19 Dec 2026; merge once CI passes on the pull request. Not done: G0's end-to-end proof on staging (no staging environment yet; done later the same day, next row) | Mwapsam (owner) | `docs/engineering/migration-self-review.md` (`20261219000000`–`0004`) |
| 2026-12-19 | **G0's end-to-end staging proof passed**, accepted by Mwapsam (owner): Phase 1 run end to end on staging through `docs/api/README.md` steps 1–14. The first run found one defect (a variance approval request left pending after a matching recount), fixed test first; steps 8 and 12 then passed on the fixed build. This is one G0 item, not G0: the other criteria in §4 still need their evidence and owners' acceptance, branches wait for U6, and the run is not independently reviewed or Verified | Mwapsam (owner) | `docs/engineering/g0-staging-run-2026-12-19.md` |
| 2026-12-19 | **Request-limit quotas accepted** by Mwapsam (owner): 120 requests a minute per user, 120 per terminal, 1,200 per organization, counted in each API process's memory (05 §4, Rate limiting). Changing them is a code change with its tests | Mwapsam (owner) | `apps/api/src/limits.rs` (`Quotas::ACCEPTED`) |
| 2026-12-19 | **Sign-in limited per client address**, asked for by Mwapsam, test first: requesting a code, verifying it and refreshing a session are each counted per address in a ten-minute window, before the body is read; an IPv6 client counts by its /64. Quotas 30, 60 and 120 accepted by Mwapsam the same day. The client address now comes from `API_TRUSTED_PROXIES` (addresses or CIDR ranges, walked from the right of `X-Forwarded-For`), which replaces the single `API_TRUSTED_PROXY`; config refuses the old name. Found while building it: behind an edge and a container gateway the old setting could name only one hop, so on staging every client counted as the gateway's address, including for device-enrollment failures | Mwapsam (owner), quotas included | `apps/api/src/client.rs`, `apps/api/src/limits.rs`, `apps/api/src/limited.rs` |
| 2026-12-19 | **Staging performance baseline accepted** by Mwapsam (engineering lead): 844 requests, none failed, cash reconciled. **Provisional latency targets**, end to end at the client: create, tender and receipt read p95 ≤ 750 ms, p99 ≤ 1,200 ms; the owner's sales list p95 ≤ 900 ms, p99 ≤ 1,500 ms; to be reviewed after measurements from real POS devices. **Client networking requirements** added to 05 §4 (connection reuse, compression, timeouts, retries with the same key). Owner sales-list investigation Open (first attributed to loadgen not asking for compression; Run 3 the same day disproved that, and the cause isn't proven yet: `docs/engineering/performance-baseline.md`); multi-organization capacity, endurance and network-condition tests deferred, not blocking G0. The baseline shows the tested workload runs correctly, not maximum capacity | Mwapsam (engineering lead) | `docs/engineering/performance-baseline.md`, 05 §4 and §6 |
| 2026-12-19 | **Returns and cash refunds staging run accepted, release gate open** (Mwapsam): the run (`docs/engineering/refund-staging-run-2026-12-19.md`) is accepted as evidence that the tested workflow behaves correctly, not as acceptance for merchant release. **Till cash sufficiency is a release blocker**: fixed test first the same day (a payout locks the till session and is refused `insufficient_cash` rather than take expected cash below zero, including when two payouts race), awaiting deployment and a staging retest. Audit attribution (requester, approver and paying cashier traced to one refund) is still to be verified on the host. The `self_approval` message now names refunds; the code is unchanged. The Owner's self-approval test refund stays pending until a second approver can decide it. Next: TEAM-05's second-Owner approval | Mwapsam (owner, engineering lead) | `docs/engineering/refund-staging-run-2026-12-19.md` |
| 2026-12-19 | **Phase 2 started by owner override, before G0 has passed** (Mwapsam, every recommended option): G0's open items (USR-04, TEAM-05's approval flow, staging infrastructure evidence, the secret-rotation record) continue in parallel, and G1 can't pass before G0. **V4b decided: retail owns inventory.** V25 and V24 stay Open (cash only, walk-in only). The first slice is **returns and cash refunds** (POS-14, POS-15), built test first with these decisions: a return is recorded and authorized at once by an Owner or Manager (new permission `return.authorize`) and never creates a refund; any Owner, Manager or Cashier may request a cash refund (new permission `refund.request`) against one return, capped under lock at what the return is worth; the refund is decided through workflow's approvals (new kind `cash_refund`, the existing `/v1/approvals`; 05's `/authorize` endpoint dropped), never by the requester, with no single-Owner exception (R7; N1's safe default); the opener of the till's open session pays it out, recording a `refund_out` cash movement that cash-up subtracts. No return window: the refund policy stays Open. DEC-37 stays at its safe default (every refund approved). Migrations `20261219000005`–`20261219000007`: self-reviews approved by Mwapsam 19 Dec 2026 (condition 8); they merge once CI is green on the pull request | Mwapsam (owner) | `docs/engineering/migration-self-review.md`; 05 §2; 04 §8.4 |
| 2026-12-19 | **G0 evidence reports from CI, and the job queue not applicable for G0**, asked for by Mwapsam: CI keeps the full test output (`test-report`) and gitleaks' redacted report (`gitleaks-report`) as artifacts; a smoke suite (`ops/smoke/smoke.sh`) runs in the `container` job and, by hand, against staging (`Staging smoke` workflow); it changes nothing and never signs in. These CI steps are prepared, not verified, until a GitHub run confirms them. No Phase 1 behaviour needs a job queue, so it is recorded as not applicable for G0 and built with the first feature that needs one | Mwapsam (owner) | `docs/engineering/g0-evidence.md`; `.github/workflows/` |
| 2026-12-19 | **TEAM-05 step-up and ownership rules decided** (Mwapsam): step-up follows 04 §8.0 and CR-5, not a session-wide window: a fresh signature from the session's sign-in device key over a one-time challenge bound to the user, session, organization, command kind and idempotency key, consumed by that command once, within 2 minutes. With two or more active Owners, changing another Owner's role and any change to or from Finance needs an independent Owner's approval (never the requester's), with step-up by both; a sole Owner promotes or invites as Owner or Finance alone, with an action-bound step-up and an audit record, and the exception never applies once a second Owner exists (01 TEAM-05, 05 §5). Step-up built test first the same day (migration `20261219000008`; self-review approved by Mwapsam the same day, merges once CI passes on the pull request). The approval flow is next | 01 TEAM-05, 04 §8.0, 05 §2, §4, §5 |
| 2026-12-20 | **TEAM-05 approval flow built, test first** (Mwapsam: "Yes" to starting it, 19 Dec 2026): with two or more active Owners, promotions and invitations to Owner or Finance, demoting another Owner and changes off Finance open a role-change request; another Owner, never the requester or the member it changes, approves it through `/v1/approvals` with step-up; organization rechecks and applies it, or ends it `lapsed`; the requester may withdraw it. A sole Owner acts alone with step-up. Migrations `20261219000009`–`0010` self-reviews approved by Mwapsam 20 Dec 2026. Flagged, not decided: suspending or removing an Owner stays direct; 05 §5's "independent ops approval" for ownership changes conflicts with 01 TEAM-05's "another Owner" (01 governs the build; G1 item for Mwapsam); pending requests do not expire. Built, not verified | 01 TEAM-05, 02 §6, 04 §1, 05 §2, §5 |
| 2026-12-21 | **Data export (POS-18) decided and built**, test first (Mwapsam: "build the data export with these recommendations"). A new permission `data.export` for Owner, Manager and Finance; sales, products, returns, cash refunds and till sessions; staff by id only; CSV streamed and never stored (D-13's safe default, so D-13 stays Open); at most 366 days; every export audited. Migrations `20261221000001` and `20261221000002`: self-reviews approved by Mwapsam 21 Dec 2026. Proposed: 1,000 rows a page, the column names, amounts in ngwee | 01 POS-18; 02 §6.6B; 04 §8.4; 05 §2 |
| 2026-12-21 | **Phase 2 continues with reports; the rest deferred** (Mwapsam: "continue phase 2 and defer the rest"). Deferred, still Open, not decided: with exactly two Owners, neither can demote the other, because the requester and the member changed are both refused as approver; suspending or removing an Owner needs no approval; 05 §5's "independent ops approval"; pending role-change requests never expire; G0's remaining evidence (USR-04, staging infrastructure, the secret-rotation record). POS-17's sales, products and cashiers reports are built test first (migration `20261221000000`, self-review approved by Mwapsam 21 Dec 2026); export (POS-18) and inventory (POS-13) follow | 01 POS-17, TEAM-05; 04 §8.4; 05 §2 |
| 2026-12-23 | **V25 built** (Mwapsam's instruction after the decision above), test first and in the order given: tenders (several a sale; `cash` or `recorded_external`), settlement that reconciles exactly to the payable amount, change against the cash part only, audit and reporting apart from cash, no extra permission, idempotent retries, and tests for partial and split payments, change, refunds, cash-up, reports, permissions and isolation. Chosen by Mwapsam from options: one tender a request with its own key, the sale staying open until covered; cash refunds capped at the cash the sale kept (`exceeds_cash_paid`); a deployment setting, off by default (`POS_RECORDED_TENDERS`); a sale holding a recorded tender can't be abandoned. Required by Mwapsam as tests: concurrent tenders can't overpay or complete a sale twice; a retry with the same key never duplicates payment; a new key is a new tender that can only cover what is left; the cash-refund cap holds across partial returns; abandoning never discards a recorded tender; a till won't close while a sale is open; the setting off behaves as before. Proposed, not decided: at most 10 tenders a sale, the four methods (`mobile_money`, `card`, `bank_transfer`, `other`), a reference of 1 to 64 characters, `abandon_out`, and the codes in 05 §2. Migration `20261223000000`: self-review approved by Mwapsam 23 Dec 2026. Not enabled anywhere: G1's configuration record is what turns it on. U6 not started | Mwapsam | 01 POS-19, POS-20, 02 §6.7, 04 §8.4, 05 §2 |
| 2026-12-24 | **U6 slice 1 built: branches and tills** (Mwapsam: "start U6, the minimal branch model"; scope chosen: slice 1 only, receipts keep `B01`, a till may move when it has no open till session), test first. Shared `branches` (`is_default`, CR-10 trigger, one default an organization, every organization given its default branch by a trigger and a backfill), the `branch_v1` view, `POST`/`GET /v1/branches` and `PATCH /v1/branches/{id}` (rename) with permission `branch.manage` (Owner); `retail.tills.branch_ref` backfilled and NOT NULL, `POST /v1/tills` takes an optional `branch_id`, `GET /v1/tills` shows it, `PATCH /v1/tills/{id}` moves a till (refused while a till session is open or counting). Migrations `20261223000001`–`0003`, **self-reviews drafted, awaiting Mwapsam's approval**; they merge once approved and CI passes on a pull request. Not built, in later slices: the branch on sales and till sessions, reports and exports by branch, a member's home branch, closing a branch. Roles and stock stay organization-wide. Recorded by Claude from the session; not independent. |
| 2026-12-23 | **V25 and U6 decided; recorded only, nothing built** (Mwapsam, adopting a recommendation, with its open details chosen: a recorded tender is audited and reported separately with no extra approval or limit; roles stay organization-wide; record only this session). **V25:** cash and `recorded_external` tenders, split tenders, recorded by any member who may take a tender, labelled "recorded by cashier", never verified and never till cash, change against the cash portion only. Split and recorded tenders stay off until built and tested, and G1's configuration record enables them; the pilot can include them only then. **U6:** a minimal branch model with a default branch, attribution of users, tills and transactions, organization-wide and per-branch reports and exports, audited branch changes; stock stays organization-wide. Building U6 needs a default branch for every existing organization, and receipts keep `B01` until then. Still Open at their safe defaults: V24, V23, DEC-37. Approving these is not G1 or pilot readiness | Mwapsam | 01 §9, POS-19, POS-20, 04 §8.4 |
| 2026-12-24 | **V24 decided in part and built: customer records** (Mwapsam, every recommended option). commerce owns them (04 §8.2). A record holds a required name, an optional phone (unique per organization) and an optional note, and a flag that the customer was told it is kept; nothing else, and no marketing use. Erase on request blanks the name, phone and note and keeps the row; every create, edit and erase is audited with ids only. Owner and Manager write (`customer.manage`), Owner, Manager, Cashier and Viewer read (`customer.read`), Finance neither. **Built 25 Dec 2026:** a sale may name a customer when it is created (`customer_id`, fixed, an active customer of the organization), shown on the sale with the customer's current name to readers who may read customers, and `GET /v1/sales?customer_id=` is the purchase history; no name on receipts, reports or exports; the link stays after an erase. Migrations `20261224000007`–`0008`: self-reviews approved by Mwapsam 25 Dec 2026. **Not built:** a customer on receipts and exports, a till-terminal customer read. **Not decided:** the legal basis for holding the data (a pilot-entry item). Migrations `20261224000005`–`0006`: self-reviews approved by Mwapsam 24 Dec 2026. |
| 2026-12-25 | **V23 decided, half-up rounding added, and built the same day; a customer-name point decided** (built: `GET` and `POST /v1/tax-rates`, the rate and tax part kept on each sale, the tax part on the sale and its receipt; migrations `20261225000000`–`0001`: self-reviews approved by Mwapsam 25 Dec 2026; the sales and cashiers reports show the tax part, built the same day, with migration `20261225000002`: self-review approved by Mwapsam 25 Dec 2026; exports not built) (Mwapsam; the details chosen are every recommended option). **V23:** prices already include tax, so totals, change and cash-up do not change; the receipt and reports show the tax part of what was paid (for a 16% rate, K100 shows K13.79 tax and K86.21 net). One percentage rate per organization, set by the Owner with a start time (`tax.manage`, Owner only, audited, no second approval; Manager and Finance may read it); each change is a new immutable start-dated row; a sale snapshots the rate in force when it is created, so history, returns and reports never change; no rate set means no breakdown, as today. The rate itself is the Owner's to enter: Scanpay supplies none. **Not decided:** exempt or zero-rated items, a rate per product, rounding of the tax part, and whether the tax part appears in exports. **Customer name:** it is not on receipts or exports, and a sale needs no customer (as built 25 Dec 2026). |
| 2026-12-25 | **Phase 2's last code items chosen, and V17 and V28 partly decided** (Mwapsam, every recommended option). **Phase 2:** tax in the sales and returns exports, an audited Owner-only command that rebuilds an organization's report totals, the two-Owner demotion rule (the member being changed may approve a demotion of themselves) and approval for suspending or removing an Owner (another Owner, with step-up; a sole Owner can't be removed; an Owner may remove themselves while another remains). **V17:** an offline sale may be synced up to 72 hours after it was made; older sales, and sales from a revoked device or a closed session, go to a review queue where an Owner or Manager accepts or rejects them, audited, and never the member who synced them (R7); a changed price or a deactivated product is accepted at the price paid and flagged (POS-22). **V28:** an offline receipt carries a provisional reference `P-<till code>-<device counter>`, unique per device; the server assigns the normal organization-unique number at sync and keeps both linked. Not yet decided: the sync API's shape, what a rejected sale leaves behind, and how a device gets its counter. |
| 2026-12-26 | **Phase 3 slice 1 built: `POST /v1/sync/sales`** (Mwapsam: "build phase 3"; chose one finished sale per request, a rejected sale kept as a record with its reason and never a sale, the device keeps its counter and the server only checks a reference is unused, and slice 1 to accept a clean sale). Test first except the domain unit tests, which were written with their code. A sale the device made offline within 72 hours, with the till session open, every unit price the catalogue's now and products active, is created, tendered in cash and completed in one transaction, keyed by its sale id; its provisional reference `P-<till code>-<counter>` is recorded against it (migration `20261226000000`, self-review approved by Mwapsam 26 Dec 2026). Anything needing review is refused, stored, with nothing created. **Not built:** the review queue and its accept and reject (POS-22), flagging a changed price, finding a sale by its provisional reference, and the rest of G2. Phase 2's Owner suspend or remove approval was unbuilt then and is built the same day (below) |
| 2026-12-26 | **Phase 3 slice 2 built: the review queue** (Mwapsam: "build the review queue"; chose: the cash goes on the till's open session at acceptance, else it waits; all four reasons held whole; an Owner or Manager with `sync.review`, never the member who synced it; the price the device charged, flagged). An offline sale older than 72 hours, with a changed unit price, a product no longer sold or no open session is held (202) instead of refused; `GET /v1/sync/held`, `POST /v1/sync/held/{id}/accept` and `/reject` decide it, audited. Migrations `20261226000001` (permission) and `20261226000002` (`held_sales`, `offline_sales.flags`), self-reviews approved by Mwapsam 26 Dec 2026. **Not built:** finding a sale by its provisional reference, and the rest of G2. Phase 2's Owner suspend or remove approval was unbuilt then and is built the same day (below) |
| 2026-12-26 | **Phase 2 complete in code: approval for suspending or removing an Owner built, test first** (Mwapsam, 25 Dec 2026, every recommended option: another Owner approves with step-up, as for a demotion; the Owner concerned may not approve it; a sole Owner can't be suspended or removed; an Owner may remove themselves with step-up while another Owner remains). `POST /v1/members/{id}/suspend` and `/remove` for an Owner now need the caller's step-up for `change_member_status` and open a request that a third Owner approves through `/v1/approvals` (202 `pending_approval`), applied by the worker's `apply_role_change`, which rechecks the requester, the member and that the member did not approve it themselves (`subject_approved`). **Consequence for Mwapsam to confirm:** with exactly two Owners neither can suspend or remove the other against their will (`no_independent_owner`); an Owner can always leave themselves, and a third Owner is needed to end another. An Owner can't suspend themselves; reinstating an Owner stays unguarded. Migrations `20261226000003` (`role_change_requests` kinds `suspend` and `remove`) and `20261226000004` (the step-up action `change_member_status`): self-reviews approved by Mwapsam 26 Dec 2026. Built, not verified | 01 TEAM-05, 05 §2 |
| 2026-12-18 | **Cash sales built** (Phase 1 slice 5), asked for by Mwapsam, test first: create a sale open with its lines, tender it in cash (which completes it and issues its receipt number), void it while open, read it; a till session can't close with open sales (`open_sales_remain`). Decided by Mwapsam the same day: the completing tender issues the receipt number (`B01-<till code>-<sequence>`, B01 until U6); a line is a product and a quantity, its name and price snapshotted by the server; voids only at a terminal of the sale's till (an Owner or Manager may void there in an R-10 takeover; creating and tendering stay with the opener); a sale id is a UUID v7 at most 10 minutes old and 2 ahead of the server clock. Migration `20261218000009`, self-review approved by Mwapsam 18 Dec 2026; merges once CI passes on the pull request. Proposed: the line, quantity, payable and reason limits; keeping the receipt number only in `receipts`; no `pos_sale.completed` event until something consumes it (V27: no posting). |
| 2026-12-17 | **Authentication and `CommandTx` started**, scoped by Mwapsam: the first slice is `create_organization` only (organization-scoped commands wait for organization's membership view), and `shared.command_keys` is one table with two scopes (migration `20261217000012`; its self-review was approved by Mwapsam the same day, and it merges once CI passes on the pull request). Built test first: `authenticate` (opaque access token to live session through `shared_auth`), the runner for commands before an organization exists, and `create_organization` with `organization.created` naming the founder. No HTTP endpoint until sign-in can issue tokens | Mwapsam | 05 TX-1 to TX-11 |
| 2026-12-17 | **TX-1 refinement and the create-organization key decided** by Mwapsam after an external review: `scanpay-db` alone creates the pool and connects; the transaction crate never connects, and alone begins transactions and sets role, tenant context and timeout (the review's dependency from the transaction crate on `scanpay-db` was rejected because it breaks TX-12 item 1). `create_organization` is keyed to the signed-in user, UNIQUE (`user_id`, `command_kind`, `key`) with a request fingerprint, in one transaction with the organization, audit and outbox (05 §4). The review also confirmed that `shared_producer` cannot enumerate organizations through the `shared_auth` functions; a rate-limit test for `user_by_phone` comes with the sign-in endpoint | Mwapsam | 05 TX-1, TX-12 |
| 2026-12-17 | **Users and sessions migration scoped** (`20261217000011`): access tokens are opaque, stored as hashes and checked in the database on every request; sign-in looks up through `shared_auth` functions, then writes as `shared_producer` with `app.user_id` set; OTP challenges only through two functions; auth tables only (`user_identifiers_v1` waits for invitations, as an exact lookup). Its self-review was approved by Mwapsam the same day, including EXECUTE on the lookup functions for `shared_producer` rather than `scanpay_app` (ADR-017 A2 refinement); it merges once CI passes on the pull request | Mwapsam | §2A condition 8 |
| 2026-12-17 | **First shared migration scoped** (`20261217000010`): organizations, audit records, outbox and `organization_v1` only; every producer gets USAGE on `shared` (table grants limit it); contract views are handed to `<domain>_contract` through a new SET-only grant to `scanpay_owner` in `bootstrap.sql`; organization status moves only forward, with no reinstatement until it has its own command. Its self-review was approved by Mwapsam the same day; it merges once CI passes on the pull request | Mwapsam | §2A condition 8 |
| 2026-12-17 | **R-04 to R-11 decided**, every recommended option (`docs/decisions/2026-12-17-R-04-R-11-options.md`): authorization inside the transaction (R-11); a revocation committed after a command's check doesn't stop it, bounded by the transaction timeout (R-04); an authorization refusal is audited in the same transaction, in the device's organization (R-05); enrollment codes of about 50 bits, 10-minute expiry, keyed hash, 10 failures per address per 10 minutes (R-06); `idempotency_conflict` everywhere (R-07); named tests for every CR row (R-08); handlers have no effect outside their transaction, so automatic retry is safe (R-09); one cashier per till session (R-10). Applied to 02, 04 §8.0 and 05 §4. Decided directly while solo; the independent review may reopen any item | Mwapsam | Checklist §4 |
| 2026-12-17 | **R-01 decided: the organization is bound to the session.** `select_organization` checks an active membership and issues a user session bound to that organization; switching organization means a new check and a new session. Commands carry no organization id, and every command still rechecks membership (TX-5). Device commands take the organization from the device record | Mwapsam | 04 §8.0.3–8.0.4; 05 §2, TX-2 |
| 2026-12-17 | **TX-12 item 1 decided: a small dedicated crate** holds `CommandTx`, `ReadTx` and `Authenticated`. Domain crates depend on it; it never depends on `crates/infra/*`; `scanpay-db` builds the handles | Mwapsam (as engineering lead) | 05 §4 TX-1, TX-12 |
| 2026-12-17 | **V20 direction decided: an open-sale lifecycle in Phase 1.** A sale is created open, then completed by a cash tender or voided while open with a reason. The spec changes are drafted as Proposed in `docs/change-requests/2026-12-17-CR-V20-open-sale-lifecycle.md`; V20 stays Open until Mwapsam approves them, and no void or open-sale code is written before then | Mwapsam | CR-V20; register V20 |
| 2026-12-17 | **CR-V20 approved; V20 decided:** the open-sale lifecycle (create open, tender to complete, void while open with a reason; one winner under lock; prices fixed at creation; no line editing; receipt numbers only at completion; till close refused with open sales). Edits applied to 01, 02, 04 §8.4, 05 §2, 06 and `CLAUDE.md` | Mwapsam | CR-V20 |

### Open-decision register

No decision that affects financial correctness may still be open when the matching implementation is approved (OPEN-CODE: build only the safe default until then). By Phase 0 exit, every row has a named owner, a deadline or gate dependency, and a stated consequence if it slips. A decision may stay open only if it does not block the next stage. It closes when it links to the signed decision, the implementation that enforces it and the evidence that proves it.

| Decision | Accountable owner | Latest decision point | Status |
| --- | --- | --- | --- |
| Ledger accounting and settlement model | Finance + engineering | Before Phase 5 ledger tables | Open |
| Canonical state and evidence rules | Product + engineering + finance | Before financial-path implementation | Drafted in 00 v1.1 |
| MTN Zambia API, callbacks, queries, statements | Engineering + partnerships | Phase 5, before G4 (MTN sandbox) | Open |
| Direct integration vs aggregator (DEC-27) | Product + engineering + partnerships | Phase 5, before MTN integration starts | Open |
| Database enforcement and tenant isolation | Engineering + security | Before G0 passes | Drafted in 00 §5 |
| Authentication and recovery policy | Product + security | Before G0 passes | Drafted in 05 §4 |
| KYC requirements and merchant eligibility | Compliance + operations | Before G1 onboarding (written for the old payments G1; whether POS-only pilot merchants need KYC is not decided: see V26) | Open |
| Infratel hosting arrangement, backup and DR targets | Engineering + operations | Before production architecture approval | Selected; confirmation open |
| Refund policy, fees, manual exceptions | Product + finance + operations | Cash refunds: before Phase 2 refunds (DEC-37). Provider refunds, fees and exceptions: Phase 5, before G4 | Open |
| Legacy obligations settlement and record retention | Finance + counsel | Phase 0 | Open |
| Legal and provider conditions, limits (Phase 5) | Compliance + product | Before G5 | Open |
| Card partner and card-data scope | Partnerships + security | Before card sub-gate | Open |
| Media build vs buy (voice and calls; was the old G4) | Product + engineering | Deferred with calls; no gate assigned | Open |
| No live activation before authorization; gate meanings (00 §8) | Product + compliance + operations | Before release criteria are approved | Drafted in 00 v1.3 (gate meanings updated 17 Dec 2026) |
| Provider statement import, reconciliation completeness, exception resolution | Finance + engineering + operations | Phase 5, before G4 passes | Open |
| SLOs, alert thresholds, runbooks, on-call ownership | Engineering + operations | Targets in G0; proven before G1 and pilot | Open |
| ZRA eligibility and certification path | Compliance + product | Before any compliance claim | Open |
| Architecture decisions DEC-23–DEC-37, C1–C6, N1–N13 (full register: Baseline 2.0 §15) | Owners per Baseline §15.3; named individuals to be assigned by the product owner | Before building the code path each one governs (OPEN-CODE) | Open |
| One vocabulary for payment states and refund vs reversal (N13) | Product + finance | Before Phase 5 payment states; tender origins use working names until then | Open |
| Approver for refunds in sole-Owner businesses (N1) | Product + security | Before Phase 2 refunds; until then a sole Owner can't approve their own refund (R7) | Open |
| ZRA receipt position for pilot merchants | Compliance + product | Before the pilot (V26) | Open |

### POS-first register (copied word for word into 01 §9 and summarised in CLAUDE.md)

**Decided (product owner):** V1 POS-first, unified platform, retail first (15 Dec 2026), amended 17 Dec 2026: four products (Retail, Restaurant, Fuel, Transit), one per organization, each its own lifecycle as a module inside `retail`; Phase 4 order Restaurant, Fuel, Transit (amended specs Proposed; no Phase 4 build authorised) · V22 provider-agnostic, payments in Phase 5 (15 Dec 2026) · freeze process removed (15 Dec 2026) · backend-only repo; TDD, SOLID, KISS (17 Dec 2026) · V20 open-sale lifecycle (17 Dec 2026, CR-V20).

**Proposed:** OPEN-CODE (engineering lead) · PROV (engineering lead + compliance) · V19 destination versioning (Phase 5) · R-7y seven-year transaction records (Phase 5).

| ID | Decision | Owner | Blocks | Safe default until decided |
| --- | --- | --- | --- | --- |
| V4a | Product catalogue and prices: **retail (decided by Mwapsam 18 Dec 2026)**. Minimum Phase 1 product contract defined in 04 §8.4 | Engineering lead + product | — | Decided |
| V4b | Inventory and stock movements: commerce or retail | Engineering lead + product | Phase 2 stock | **Decided 19 Dec 2026 (Mwapsam): retail**, beside its products and sales, so a sale's stock movement is written in the sale's own transaction. Stock itself is not built yet |
| V20 | Void policy. **Decided 17 Dec 2026 by Mwapsam (CR-V20):** an open-sale lifecycle. A sale is created open, completed by its tender, or voided while open with a reason; void permission per DEC-31 (Owner and Manager; a Cashier only their own sales). Reason codes: free-text reason required until a code list is needed | Product | — | — |
| V29 | Sale completion and cash tender semantics (04 §8.4) | Product + finance | Sale completion | 04 §8.4 defaults |
| V23 | Sales tax: inclusive or exclusive; rates; exempt items. **Decided 25 Dec 2026 (Mwapsam), recorded only: prices include tax; one percentage rate per organization, start-dated and changeable, set by the Owner; a sale keeps the rate it was made at. Exempt and zero-rated items are not decided** | Product + finance | Tax lines | Prices as entered; no tax breakdown until built |
| V24 | Customer records: owner and data-protection basis. **Owner and shape decided 24 Dec 2026 (Mwapsam): commerce, name, optional phone and note, informed flag, erasable, built behind no flag; the legal basis is not settled** | Product + security | Customers (Phase 2+) | Walk-in sales unless a sale names a customer (built 25 Dec 2026) |
| V25 | Recording non-cash tenders: who, evidence, label | Product | Recorded tenders, pilot included | **Decided 23 Dec 2026 (Mwapsam, adopting a recommendation):** tender types are cash and `recorded_external`; split tenders are allowed (several tender lines settle one sale); any member who may take a sale's tender records one (cashiers and above, by their sale permissions); the payment method is recorded with an external reference where there is one (not required); labelled "recorded by cashier", never provider-verified and never counted as till cash; reported apart from verified payment totals; change is worked out against the cash portion only; audited and reported separately, with no extra approval or limit. Provider-verified states arrive in Phase 5. **Built 23 Dec 2026** behind the deployment setting `POS_RECORDED_TENDERS` (off by default, so cash only until it is turned on), with the migration approved by Mwapsam 23 Dec 2026 |
| V28 | Receipt numbering scope, format, offline provisional references, reprints. **Offline part decided 25 Dec 2026 (Mwapsam): provisional reference `P-<till code>-<device counter>`, linked to the final number** | Product + engineering | Before Phase 3 | Server-issued, organization-unique, online only |
| V17 | Offline sync contract and conflict resolution. **Partly decided 25 Dec 2026 (Mwapsam): 72 hours, review queue resolved by Owner or Manager, flagged conflicts accepted at the price paid; API shape open** | Product + engineering | Phase 3 | Online only |
| U6 | Branches | Product | Branch tables | **Decided 23 Dec 2026 (Mwapsam, adopting a recommendation):** a minimal branch model: an organization has one or more branches and always a default one; users, tills and operational transactions are attributable to a branch; reports and exports can be organization-wide or per branch; branch access respects organization isolation and permissions, and roles stay organization-wide (DEC-31 unchanged: a member sees every branch); creating, changing and assigning branches is audited. Stock stays one level per organization: branch inventory and transfers are a separate later decision. **Slice 1 built 24 Dec 2026** (branches and the default branch, tills in a branch, moving a till); **not built yet:** the branch on sales and till sessions, reports and exports by branch, a member's home branch. Receipts keep `B01` |
| DEC-31 | Roles: **decided 17 Dec 2026**: Owner, Manager (supervisor), Finance, Cashier, Viewer; fixed list; Phase 1 permissions in 05 §2; platform admin is the only Phase 1 staff role | Mwapsam | Permissions | Decided |
| DEC-37 | Till and cash rules: rounding, variance and refund thresholds | Product | Cash-up and refunds | No rounding; supervisor approval for every refund and variance |
| V26 | Merchant pilot: entry conditions, success measures, ZRA | Product + compliance | The pilot | No pilot |
| V27 | Ledger scope before Phase 5 | Product + finance | Finance posting | No posting; reports from read models |
| V21 | Migration stream until G5: resettable or forward-only | Engineering lead + security | Migration policy | Strictly forward-only |
| ADR-018 | Device enrollment and cashier sign-in on a shared terminal (PIN or user credential), session lifetimes (Proposed; not written; direction in 04 §8.0.3) | Engineering lead + security | `devices`, `cashier_sessions` | Cashier signs in with their own user credential; no PIN |
| ADR-019 | Audit and outbox write grants: INSERT-only, or a `SECURITY DEFINER` function under strict rules (Proposed; not written; direction in 04 §8.0.7) | Engineering lead + security | Shared audit and outbox grants | INSERT-only |
| D-09 | Read-model ownership: a reporting schema with projections written by a designated worker role, each with a source-event contract and owner; no reporting domain (recommended) | Engineering lead | Report projections | Reports read domain contract views |
| D-10 | Approval execution is synchronous: the owning domain verifies the approval contract, rechecks the business conditions and executes in one transaction; events only notify (recommended) | Engineering lead + product | Approval-gated commands (Phase 2 refunds and variances) | No approval-gated command is built |
| D-12 | Receipt semantics before Phase 5: retail receipts and payment receipts kept apart; unique (not gapless) numbering unless V28 requires gapless; how voids, returns and reversals reference originals | Product + finance | Phase 5 payment receipts | Retail receipts only, unique per organization |
| D-13 | Shared document and file store: not specified. `CLAUDE.md` lists documents in shared's scope, but 04 §8.0 Draft 0.1 doesn't cover them. Needs the documents record (`file_document_ref`), encrypted object storage (`crates/infra/storage`), hashes, access logging, retention, and tenant isolation of stored files. Users today: Phase 2 data export (if delivered as a file rather than streamed), Phase 5 KYB documents (`kyc.documents`) and statement imports (`statement_imports`), deferred messaging media. When activated, the specification must cover: organization-scoped authorization at both the metadata and the object-storage level (random object keys or encryption alone are not tenant isolation); hash verification; encryption at rest and in transit; access authorization and audit logging; retention, deletion and legal holds; malware scanning and content validation; backup and recovery; expiry of temporary access links. Recording D-13 approves no document-store architecture | Engineering lead + security | Any feature that stores a file: specify before the first one is built (earliest Phase 2 data export; otherwise Phase 5) | No stored files: no persistent file uploads, no object-storage implementation, and no temporary file store that could become infrastructure by default. File-like output (such as the Phase 2 export) is streamed in the response, never stored. Not a Phase 1 entry condition |
| V5 | Restaurant open orders, bills and split bills (Restaurant module). **Decided 26 Dec 2026 (Mwapsam, adopting every recommended option):** Phase 4 starts by owner override (G1 and G2 not passed); the first slice is the `product` setting, tables and open orders, then modifiers, kitchen tickets, bills and split bills, one slice each. An open order is the work and a bill is the money: a bill is produced from an order, freezes its lines, prices and tax (the V23 rate in force when the bill is produced) and is what tenders attach to; a bill can be voided before any tender, which reopens the order; a fully paid bill completes, gets a receipt number and takes stock out as a retail sale does. Split bills: at billing, by lines or into N equal parts (the last part takes the rounding remainder), each part its own bill with its own receipt, tenders and tax; no re-split once any part has a tender. A table is a named place per branch, free or open; an order sits at one table or none (takeaway); no floor plans, merging or moving. Modifiers are named, carry a price change kept on the line as at that time, and are not stock items. Sending an order writes a kitchen ticket (what, when); lines added later make a new ticket; the API records and lists tickets, and printing, display screens and course timing stay with clients. A tracked menu item (V4a) takes units out when its bill completes; recipes and ingredients are not decided. Not decided: tips and service charges, moving or merging tables, corrections after tender, V30. | Product + engineering | Phase 4 Restaurant | Decided |
| V3 | Fractional quantities (litres dispensed, Fuel module) | Product + engineering | Phase 4 Fuel | Integer quantities |
| V2 | Where transit ticketing lives (ten-domain rule); recommended: a module inside `retail` | Engineering lead + product | Phase 4 Transit | — |
| V30 | Changing an organization's product after onboarding: migration and historical-data strategy | Product + engineering | Product switching | Not supported; the product is fixed at onboarding |
| V31 | Corrections to a fuel transaction after tender (wrong quantity, wrong transaction or attendant) | Product + finance | Fuel corrections | Not supported; void only before tender (V20) |

**Phase 5 only** (design input: `docs/findings/2026-12-15-payment-settlement-design-notes.md`; none blocks Phases 1–4): SM and DEC-18 (decided as intended design) · V6 legal confirmation · V7 MTN written approval · V8–V16 payout, float, refund, commission, Zamtel, safeguarding, rounding, fraud · V18 Airtel · MTN refund support · DEC-34, DEC-35.

**Changes needed outside this repo** (Phase 1 entry conditions 1 and 2, §2A). An owner is a named person, or a team plus one named accountable person; "Unassigned" until the product owner names them.

| Document | Change needed | Accountable owner | Accepted (date; where recorded) | Target date |
| --- | --- | --- | --- | --- |
| 00 Product and Financial Integrity Contract | CR-00-01: GD-1, GD-2 and the BoZ framing; regulatory position; POS tender origins `cash`, `recorded_external`, `simulated`, `provider_verified` (recorded tenders never verified); meaning of G0–G5; correction terms; merchant pilot | Mwapsam (product owner) | 2026-12-17; 06 decision log. Applied: 00 v1.3 | Done |
| Architecture Baseline 2.0 | §15 register; §16 MVP and freeze gates; R2 reads one provider-backed tender per sale (CR-00-01 C7); §10.5: a note that Shared 0.7 is superseded and CR-1 to CR-11 apply to the shared-domain specification in this repo's 04 | Mwapsam (product owner) | 2026-12-17; 06 decision log. Applied 17 Dec 2026: a top note on OPEN-CODE and POS-first, §15, §16, §19, R2. §10.5 note applied 17 Dec 2026 | Done |
| Shared draft 0.7 | None: superseded by the repo specs on 17 Dec 2026. Its scope (identity, devices, sessions, organizations, branches, documents, audit, outbox, jobs; device registration and the sale-id trust policy) is to be specified in 04, meeting CR-1 to CR-11 | Mwapsam (product owner) | 2026-12-17; 06 decision log | Superseded 17 Dec 2026. Its replacement, the shared-domain specification in 04 §8.0, is Draft 0.1, not reviewed (Phase 1 entry condition 5); the dependency is not resolved until that is written and reviewed |
| Organization draft 0.4 | Every "before freeze" (branches belong to the shared domain); a note that Shared 0.7 is superseded by the shared-domain specification in this repo's 04 | Mwapsam (product owner) | 2026-12-17; 06 decision log. Freeze wording applied 17 Dec 2026; supersession note applied 17 Dec 2026 | Done |
| Workflow draft 0.3 | Every "before freeze"; a note that Shared 0.7 is superseded by the shared-domain specification in this repo's 04 | Mwapsam (product owner) | 2026-12-17; 06 decision log. Freeze wording applied 17 Dec 2026; supersession note applied 17 Dec 2026 | Done |
| Organization draft 0.4: product setting | V1 amended 17 Dec 2026: an organization business setting `product` (`retail`, `restaurant`, `fuel`, `transit`), set at onboarding and fixed until V30, published through a narrow contract view `organization_product_v1` (04 §8.4). Needed before the first Phase 4 product, not for Phase 1 | Mwapsam (product owner) | Not yet | Before Phase 4 |
| Architecture Baseline 2.0: V1 wording | V1 amended 17 Dec 2026: if the Baseline describes one shared sales lifecycle for every industry, it needs a note that each product owns its lifecycle as a module inside `retail` (ten domains unchanged) | Mwapsam (product owner) | Not yet | Before Phase 4 |
| 2026-12-26 | **Offline sync review fixes** (Mwapsam's decisions on a code review). A sale id an online sale already uses is **held** as `sale_exists`, never overwriting the online sale; it cannot be accepted over it (reject it as a duplicate), and `create_sale` refuses an id a sale or a held sale already uses; **not built:** reconciling it with the open online sale, or accepting it as a distinct sale under a new id. A **revoked device stays refused**: nothing is held, its unsynced sales are not recovered automatically, and an owner-authorized recovery is a future requirement (01, 02, 04, 06 and CLAUDE.md say so). `made_at_invalid` is never stored, judged on one database clock. Provisional references are allocated under a per-device lock. An offline sale made before a product's latest opening count takes no stock out again (`stock_skips`); **not built:** holding ambiguous cases. A sale made before the open session began, or in another cashier's session, is held (`session_closed`); a line price outside 1 to 100,000,000 is refused (`amount_out_of_range`); the tax rate is the one in force when the device made the sale. Migration `20261226000005`: self-review approved by Mwapsam 26 Dec 2026. A second review round: the member being suspended or removed never decides it even with two Owners (`ends_membership`, migration `20261226000006`, self-review approved by Mwapsam 26 Dec 2026); a recount that commits while an offline sale syncs is seen (the sale's stock levels are locked first); report counters take the organization's lock shared, so several workers count at once and only a rebuild excludes them. |
| 2026-12-26 | **`sale_exists` resolution built test first** (Mwapsam approved the rules; migration `20261226000007`: self-review approved by Mwapsam 26 Dec 2026, item 10 open). `POST /v1/sync/held/{id}/resolve` (`sync.review`, audited, idempotent, never the syncer): `duplicate` closes the hold against a paid, same-lines-and-total sale; `reconcile` completes the open same-transaction online sale with the device's cash, once; `new_sale` accepts a different sale under a server-issued id, keeping the original id and provisional reference. No path voids a paid sale. Concurrent resolution decides once. Not built: finding a sale by provisional reference. Next, by Mwapsam's priority: the two missing trigger tests (`stock_skips` insert-only, `ends_membership` immutable) and holding ambiguous opening-count sales for review instead of skipping on recording time alone. |
| 2026-12-26 | **Opening-count review hold built test first** (Mwapsam's decision: hold, don't guess; the reviewer chooses). An offline sale made before the latest opening count of a tracked product it sells is held as `stock_count_unclear` instead of being skipped on the count's recording time; its stock is untouched. Accepting it, or resolving a `sale_exists` hold by `reconcile` or `new_sale`, needs `stock: deduct` or `skip` (else `stock_decision_required`, stored; send it with a new key); `skip` is recorded in `stock_skips` with who decided. A duplicate completes nothing and needs none. Migration `20261226000008`: self-review approved by Mwapsam 26 Dec 2026; item 10 (pull request, CI) open. Not built: the provisional-reference lookup. |
| 2026-12-26 | **Provisional-reference lookup built test first, no migration** (Mwapsam chose filters on the existing lists). `GET /v1/sales?provisional_reference=` (`sale.read`; each sale summary carries `provisional_reference`, null for an online sale) and `GET /v1/sync/held?provisional_reference=` (`sync.review`; finds held, accepted and rejected sales). Both return lists, since two devices can print the same reference; a malformed reference is `invalid_request` (shape `P-<till code>-<counter>`). Not verified: the full-workspace result is reported separately. |
| 2026-12-26 | **V5 decided and Phase 4 started by owner override** (Mwapsam, adopting every recommended option; G1 and G2 not passed). and is what tenders attach to; a bill can be voided before any tender, which reopens the order; a fully paid bill completes, gets a receipt number and takes stock out as a retail sale does. Split bills: at billing, by lines or into N equal parts (the last part takes the rounding remainder), each part its own bill with its own receipt, tenders and tax; no re-split once any part has a tender. A table is a named place per branch, free or open; an order sits at one table or none (takeaway); no floor plans, merging or moving. Modifiers are named, carry a price change kept on the line as at that time, and are not stock items. Sending an order writes a kitchen ticket (what, when); lines added later make a new ticket; the API records and lists tickets, and printing, display screens and course timing stay with clients. A tracked menu item (V4a) takes units out when its bill completes; recipes and ingredients are not decided. Not decided: tips and service charges, moving or merging tables, corrections after tender, V30. First slice: the `product` setting (`organization_product_v1`, `product_not_enabled`), tables and open orders. Nothing is built yet; each later slice is its own turn, test first, with its own migration review. |
| 2026-12-26 | **Phase 4 foundation built test first: the `product` setting** (POS-26). `POST /v1/organizations` takes an optional `product` (`retail` default; `invalid_product` otherwise); `organization.created` v1 carries it (absent means retail); organization stores it once with the founding membership in `organization.business_settings`, never changed (V30 Open), and publishes it as `organization_product_v1`; retail's `require_product` refuses another product's command `product_not_enabled`, and an organization with no stored product too. Migration `20261226000009`: self-review approved by Mwapsam 26 Dec 2026, item 10 (pull request, CI) open; its backfill of existing organizations is not covered by a test. Tables and open orders are not built. Not verified: the full-workspace result is reported separately. |
| 2026-12-26 | **Restaurant tables built test first** (V5; Mwapsam chose `table.manage` for Owner and Manager, orders reusing `sale.create`, orders opened at a till in an open session, lines kept as records, cancel with a reason by the opener, a Manager or an Owner). `POST`/`GET /v1/restaurant/tables`, `PATCH /v1/restaurant/tables/{id}` and `POST /v1/restaurant/tables/{id}/close`: a table is a named place in a branch, an active name is unique per branch ignoring case, closing is final, every member reads, every route refuses `product_not_enabled` outside Restaurant. Migrations `20261226000010`–`0011`: self-reviews approved by Mwapsam 26 Dec 2026, item 10 (pull request, CI) open. Not built: orders, and the rule that a table with an open order can't be closed. Not verified: the full-workspace result is reported separately. |
| 2026-12-26 | **Restaurant open orders built test first** (V5; Mwapsam chose one open order per table, any cashier session at the till edits lines, and a device-generated order id with a server call number). `POST /v1/restaurant/orders` (cashier token, `sale.create`, at a till with an open session; the UUID v7 order id is its key), `GET /v1/restaurant/orders/{id}` (at its till only), `POST /v1/restaurant/orders/{id}/lines`, `PATCH` and `DELETE /v1/restaurant/orders/{id}/lines/{line_no}` (each an append-only record with who and when; the catalogue price kept on the line) and `POST /v1/restaurant/orders/{id}/cancel` (by its opener, with a reason; final). A table has one open order at a time and a closed table takes none; a till session can't close with an open order (`open_orders_remain`) and a table with one can't close (`table_has_open_order`). Migration `20261226000012`: self-review approved by Mwapsam 26 Dec 2026, item 10 (pull request, CI) open. Not built: Manager or Owner cancelling or editing with a member token, a list of open orders, bills, split bills, modifiers, kitchen tickets. Not verified: the full-workspace result is reported separately. |
| 2026-12-26 | **Review fixes before Restaurant bills** (five findings; Mwapsam chose to fix all five first, same branch only, opener or `till.manage` at the till, and Retail only). (1) Founding after migration `20261226000009`'s backfill no longer fails on the existing `business_settings` row: the insert keeps the backfilled setting (`ON CONFLICT DO NOTHING`), so the founder still becomes Owner. (2) An order opens only at a table of the till session's branch; another branch's table answers `table_not_found`. (3) An open order is cancelled by its opener or by anyone at its till holding `till.manage`, as for closing a till session, so a Manager can clear a departed waiter's order. (4) Retail's lifecycle commands (create, tender and void a sale; record a return; request and execute a cash refund; sync an offline sale; accept, reject and resolve a held sale) refuse `product_not_enabled` outside Retail (CLAUDE.md: one product, its own lifecycle); tills, sessions, catalogue, stock, reports, exports, receipts and reads stay shared. Test seeding now gives every organization `retail`, and the contract walk and isolation test use separate Restaurant organizations. (5) `docs/runbooks/deploy-order.md` lists `20261226000009`: stop old workers before migrating, since an old worker founds an organization without a product setting and nothing writes it later (manual repair only; no repair command). No migration changed. Findings 1–3 have tests seen failing first; finding 4's test (`retail/tests/retail_only.rs`) was written first but not seen failing, because cargo stopped at an earlier failing test binary before it ran; finding 5 is runbook only. |
| 2026-12-26 | **Two more review findings fixed** (test first). (1) The sales and refunds handlers had no answer for `product_not_enabled`, so a Retail command from another product's organization answered 500; it now answers 403 (`pos_26_a_sale_is_refused_product_not_enabled_outside_retail` and `pos_26_returns_and_refunds_are_refused_outside_retail`, both seen failing with 500 first). (2) The Restaurant table-name check lowered the name in Rust while the unique index uses PostgreSQL's `lower`, so a taken non-ASCII name could reach the index and answer 500; the check now lowers both sides in SQL (`v5_a_taken_non_ascii_name_is_refused_table_name_taken`, seen failing with 23505 first), and `TableName::key()` is removed. No migration changed. |
| 2026-12-26 | **Restaurant bills built test first** (V5; Mwapsam chose one whole-order bill, the receipt series shared with sales, void by its producer or `till.manage`, reports and exports in a later slice, and any cashier at the till produces while only the till session's opener tenders). `POST /v1/restaurant/orders/{id}/bill` freezes the order's live lines, prices and tax rate into one bill (server-issued id) and the order is `billed`; `POST /v1/restaurant/bills/{id}/tenders` takes a sale tender's body and rules (`not_permitted` for anyone but the session's opener); a cash tender writes one `bill_in` movement of what the till keeps; the covering tender pays the bill, issues its receipt number, closes the order, takes tracked products out of stock (`bill` movements) and publishes `restaurant_bill.completed`; `POST /v1/restaurant/bills/{id}/void` before any tender reopens the order; `GET /v1/restaurant/bills/{id}` at its till; a till session can't close with an unpaid bill (`open_bills_remain`). Migration `20261226000013` (self-review approved by Mwapsam 26 Dec 2026, item 10 open). Seen failing first: the 12 schema tests (before the migration), the bill domain's 9 unit tests (against stubs), the retail bill tests (they didn't compile without the commands), and the 9 API bill tests (404 against an empty router; an earlier API run failed only because the test database was down and is not counted as the red). Results: retail bill tests 14 passed, 0 failed; API bill tests 9 passed, 0 failed; contract walk, isolation and route-document tests 5 passed, 0 failed. Full workspace afterwards: 1182 passed, 0 failed, 0 ignored, 115 test binaries; `cargo clippy --workspace --all-targets -- -D warnings` clean; `cargo fmt --all --check` clean (after `cargo fmt`, layout only). Not built: split bills, modifiers, kitchen tickets, bills in reports and exports, finding or reprinting a bill by receipt number. |
| Client repos, and 03 Design Brief (in this repo, owned by the client teams) | From Phase 4, one product experience per organization (Retail, Restaurant, Fuel, Transit), with its own navigation and workflow. Cashier screens, "recorded" and "REPRINT" labels, offline queue, receipt printing, device and scanner support, aligned to the Phase 1 API contract before the first client integration against Phase 1 endpoints. In 03: the old gate references ("before G1 build freeze", "design freeze", "copy freeze", "G1 build") and the BoZ sandbox wording under "Regulatory disclosures (GD-2)" | Mwapsam (product owner) | 2026-12-17; 06 decision log | Not set: needs the owner's commitment, recorded before Phase 1 is authorised |

### Cross-references

01 PRD (requirements, gates, success measures) · 02 Application Flow (journeys and the API calls they make) · 03 Design Brief (client UX, owned by the client repos) · 04 Backend Schema (invariants, sale and cash rules) · 05 TRD (stack, API contract, security, operations, ADRs) · `docs/findings/2026-12-15-payment-settlement-design-notes.md` (Phase 5 input).
