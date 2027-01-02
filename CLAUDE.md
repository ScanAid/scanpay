# Scanpay

Scanpay is a Zambia-first **POS platform** with four products on one foundation: **Retail**, **Restaurant**, **Transit** and **Fuel** (V1). Fuel is last (30 Dec 2026); Restaurant's app screens come before the rest of Retail (31 Dec 2026). Each organization runs exactly one product, and each product has its own transaction lifecycle, built as an independently bounded module inside the `retail` domain. It is **provider-agnostic**: the POS must be complete even if no payment provider ever integrates (V22). Payment integrations (MTN, then Airtel, then Zamtel) are Phase 5. Greenfield: no legacy code, schema or data.

**This repo is the backend only**: APIs, the worker and migrations. Clients live in separate repos and depend only on the published API contracts (05). State every requirement as what the API guarantees, never as screen or device behaviour.

> Regulatory position (verbatim in 01, 06 and here): Scanpay is POS software. During Phases 1–4, Scanpay does not initiate payment transactions, receive or hold customer funds. Before any Phase 5 payment integration is enabled beyond sandbox, written legal confirmation and the relevant provider approvals are required.

## Where things stand

- Phases 1–2 (POS core, retail operations) are built; Phase 3 (offline) is partly built; Phase 4 is under way by owner override: Restaurant built, Transit being built, Fuel blocked on V3 and V31. G0 and G1 have not passed. Nothing is Verified.
- **Android POS design alignment (26–27 Dec 2026, `docs/decisions/2026-12-27-android-design-alignment.md`):** ScanPay registers businesses (no self-onboarding), closed sign-up, ScanPay staff grants and invitations, PIN sign-in at a shared till and a manager's PIN at a till (ADR-018), connecting a till with a branch connect reference. Slices R1, R2a, R2b, R3, 1a, 1, 2, 2b, 2c, 2d, 2e and 2f are built (the last of them on 2 Jan 2027: migrations `20270104000000`–`0006`, approved by Mwapsam 2 Jan 2027), and slice S, staff actions on Owners (`…0008`, approved by Mwapsam 2 Jan 2027; finding the business, `…0009` and `…0010`, approved the same day); the rest of the design is not, and the code keeps today's behaviour until its slice lands (OPEN-CODE). Screen-to-endpoint register: `docs/api/design-coverage.md`. Their migrations `20261228000000`–`0010` were renumbered from `20261227…` when merged with Transit on 28 Dec 2026 and were re-approved by Mwapsam that day; they merge once CI passes on a pull request.
- **What is built, with every migration and its approval status: [docs/engineering/build-status.md](docs/engineering/build-status.md).** Read it before starting a slice or answering "what remains". Update it (and the domain README) when a slice or approval lands.
- Phase 5 is gated externally (legal confirmation, provider approvals). No Scanpay-initiated or Scanpay-held money before G5; recorded non-cash tenders (V25) sit behind `POS_RECORDED_TENDERS`, off by default.

## Rules that apply to every task

- **Correctness First, Simplicity Always, Scale by Evidence** (`docs/ENGINEERING_PHILOSOPHY.md`, Accepted 31 Dec 2026). Work is done when it is secure, tested, recoverable, understandable and demonstrably reliable, not because it worked once. Say which of these isn't shown yet; claim speed or scale only with a measurement.
- **TDD is mandatory.** Red → green → refactor. No production code without a failing test that demanded it. Requirement IDs go on acceptance and API tests (for example `pos_01_sale_completes_only_when_fully_paid`). Every endpoint gets tests, written before the handler, for success, each refusal code, idempotent retry, same key with a different body, a cross-organization denial and a permission denial. Tests are never skipped or ignored to make CI green.
- **SOLID, KISS, YAGNI.** Handlers only parse, authorise and call the domain; a `src/db/` module touches only its own schema; new industries and providers are new modules, not edits to the sales engine; small role-specific traits, and a trait only with two real implementations or a needed test seam; domain crates never depend on `crates/infra/*`. See `docs/ENGINEERING_PHILOSOPHY.md` and `docs/engineering/verification.md`.
- **OPEN-CODE** (no freeze gate). Code may be built for any domain designed in 04, but an **Open** decision is never coded as if decided: either the behaviour is not built, or it is built with its documented safe default behind configuration and a test proving that default. A table whose shape depends on an Open decision waits. When something needs an unrecorded decision, stop and ask, or mark it Open with a recommended option. Don't invent product, finance, compliance, regulatory or provider answers.
- **AI tools never commit or push to GitHub.** Leave changes in the working copy for a person to commit. No direct pushes to `main`; tests, linters and security checks pass before any merge (`docs/engineering/branch-protection.md`).
- **Migrations (solo-development rule, 06 §2A condition 8; expires at G1 at the latest).** A migration merges only with Mwapsam's explicit approval, a completed `docs/engineering/migration-self-review.md` entry, green CI including the real-role PostgreSQL tests, and a row in `docs/engineering/solo-migration-register.md`. Never self-approve; a notification is not approval. Never edit an approved migration: changes go in a new one. Once a second engineer joins, every migration needs their approving review.
- **Status words.** Proposed = recommended, awaiting approval. Open = needs a named owner's decision. Accepted = approved. Verified = proven by passing tests and independently reviewed. Never mark anything Verified because code or docs exist.
- **Keep docs and code in step.** A change to a contract, state machine or table needs the same change in the matching document. If two documents conflict, point it out and say which governs; don't pick one silently.
- **Before implementing a feature,** find its requirement ID in 01, its journey in 02, its tables in 04, its controls in 05, and check its Open decisions. Then write the failing test.

## Documents

The six specifications are in `docs/` (check the folder for exact filenames). Read the relevant one before changing behaviour in its area.

| # | Document | Governs |
| --- | --- | --- |
| 01 | Product Requirements Document | Capability areas, requirement IDs (POS, TEAM, PAY, LED…), gates G0–G5 |
| 02 | Application Flow | Every journey, including failure and recovery; state and label mapping |
| 03 | Design Brief | Brand, UX rules, payment status labels and copy, accessibility |
| 04 | Backend Schema | Data model by domain, invariants I1–I11, module-to-domain mapping, domain specs |
| 05 | Technical Requirements Document | Rust architecture, API and idempotency rules, security, tenant isolation, operations, ADRs |
| 06 | Implementation Plan | Phases 1–5, gates and exit criteria, test matrix, decision and open-decision registers |

Held outside this repo: **00 Product and Financial Integrity Contract** (v1.3) governs 01–06; where a document disagrees with 00, 00 wins until changed. 00 numbers its rules R1–R8; the R1–R10 below are Architecture Baseline 2.0's. Also Baseline 2.0 (ten domains, decision register), Organization Draft 0.4 and Workflow Draft 0.3 (the reference level of detail for domain drafts). Shared draft 0.7 is superseded by 04 §8.0.

Other places in `docs/`: `api/` (`openapi.yaml`, served as Swagger UI at `/docs` in local and dev, and the local testing guide), `adr/`, `decisions/`, `providers/` (written provider confirmations), `runbooks/` (including `deploy-order.md`), `findings/` (spike results), `engineering/`.

## Stack and layout

- Rust modular monolith (Tokio, Axum, SQLx 0.9 proposed); PostgreSQL 17+, self-managed, one schema per domain; hosting Infratel Zambia, staging and production (ADR-008, decided 28 Dec 2026; Infratel's written confirmation still owed). Only the backend talks to MTN, SMS and KYB providers.
- `apps/api`, `apps/worker`, `apps/migrate`: the three binaries. Keep handlers thin. `apps/loadgen` is a tool, not deployed.
- `crates/domains/<domain>` (`scanpay-<domain>`): `src/domain/` is pure logic with no I/O; `src/db/` touches only that domain's schema. Each README lists its Open decisions and the code they block; update it when a decision lands.
- `crates/tx` (`scanpay-tx`): the only way domain code reaches PostgreSQL and the only crate that sets the role or tenant context. Runners: `ReadTx` (with `begin_pos` and `begin_device`), `CommandTx::run_before_organization`, `run_platform` (ScanPay staff, no organization), `run_for_invitee`, `run_member`, `run_system`, `run_pos` (cashier token), `run_terminal` (a PIN checked at a shared till), `run_guest` (a restaurant's guest, by their table's code or phone's token). Its `testing` module (feature `test-support`) gives other crates a migrated database and a `scanpay_app` pool.
- `crates/types`: validated value types (`Money`, `Currency`, `PhoneE164`, `IdempotencyKey`, `OrganizationId`, `new_id()`). Parse at the edge and pass these inward; never raw strings or floats, and never write new money or phone types.
- `crates/config` (startup configuration via `Env`; secrets never in messages), `crates/telemetry` (the only place that decides where logs go), `crates/infra/<service>` (external clients and `db`; no business rules, no domain tables).
- `migrations/`: one stream, `<timestamp>_<domain>_<description>.sql`, applied only by `apps/migrate`, forward-only (V21 Open). Roles are created outside migrations (`ops/postgres/bootstrap.sql`, `docs/runbooks/database-roles.md`); migrations hold only grants and ownership within schemas.
- `spikes/`: throwaway, outside the workspace; findings go to `docs/findings/`, then the spike is deleted. Spike code is never reused.
- **Startup sequence, shutdown, logging and tracing conventions: [docs/engineering/startup-and-logging.md](docs/engineering/startup-and-logging.md).** Read it before touching a binary's `main`, config, telemetry, or adding log events. The short version: output goes through `tracing` only (`print!` is denied); never put secrets, tokens, OTPs, PINs or personal data (phone numbers, names) in span fields or messages; audit records go to the `shared` audit table, not logs.

## Architecture rules

- **Ten domains:** shared, organization, workflow, messaging, commerce, payments, retail, finance, notifications, support. Reporting is read models, not a domain. No new domains, and no domain per industry.
- **Industry modules (04 §8.4):** each industry is an independently bounded module within `retail`, owning its tables, lifecycle, commands, refusal codes and metrics. A new industry is a new module; it never extends or modifies another industry's lifecycle. Tills, cash movements, tenders and receipts are shared through documented contracts. `sale.rs` is the Retail lifecycle only. Every Phase 4 command checks the organization's product on the server (`product_not_enabled`).
- **One writer:** each table belongs to one domain's schema and producer role. No domain writes another's tables; no cross-schema foreign keys; other domains are read only through named read-only contract views. A crate depends on another domain only through its published commands, events or contract views.
- **`shared` vs `organization`:** `shared` writes `organizations`, identity, documents, audit and outbox; `organization` writes memberships and roles, and others read them through its membership contract view. Don't create a second organization entity or write across the boundary.
- **Events:** written to the outbox in the same transaction as the change; delivered at least once; consumers deduplicate by event id and order by aggregate version.
- **Approvals** live in `workflow`. An approval authorizes one exact command once; the owning domain rechecks and executes it. Approval never means money moved.
- **Tenant isolation:** `organization_id` on every business row; `SET LOCAL app.organization_id` after authorization; RLS forced on every table; permission checked on the server for every command.
- **Database roles (ADR-017, option B):** local development connects as `scanpay_app`; every binary refuses a superuser or BYPASSRLS role everywhere, and the API and worker refuse a role that owns, or belongs to a role that owns, a schema or table. Role tests need `SCANPAY_TEST_ADMIN_URL` and run in CI.

## Financial invariants (non-negotiable; Baseline 2.0 numbering)

- **R1 Silence never settles.** A timeout, missing callback or unknown answer is never paid or failed. Only a provider query (or an approved operator resolution) decides.
- **R2 One payment per thing.** One open payment request per invoice; one provider-backed tender per sale (recorded tenders are not limited); idempotency key stored before every provider call; a retry inquires, never resubmits.
- **R3 Nothing is edited.** Corrections are new records.
- **R4 Approval is not settlement.**
- **R5 Finance posts only verified amounts**, once per source event (event names are placeholders until N13 is decided).
- **R6 Late and duplicate provider answers are harmless.**
- **R7 Two people for sensitive actions;** nobody approves their own request (except an organization's only active member for POS cash refunds, variances and held offline sales, audited as self-approved).
- **R8 Organization isolation** on every read and write.
- **R9 Sensitive actions are audited** with actor, session, reason and outcome.
- **R10 Collection fails closed.**

## API rules (05)

- **Secure:** authenticate, then check permission on the server for every command; the organization comes from the session, never the request body; RLS forced with a cross-organization test on every endpoint; parse inputs into `crates/types`; rate limits per user, terminal and organization; sensitive commands audited (R9).
- **Correct under retries:** every write takes an idempotency key (a device-generated sale id is its own key); same key and body returns the stored result, same key with a different body is refused; the server recomputes totals, tax and change and never trusts client figures.
- **Efficient:** cursor pagination with bounded pages; reports from read models; a sale is two requests, each one transaction (create open, then tender; CR-V20).
- **The contract is a deliverable.** `docs/api/openapi.yaml` stays in step with the routes: in tests `crate::app` checks every response against it (`apps/api/src/contract.rs`). A new operation also needs a step in `apps/api/src/contract_walk.rs` and a cross-organization case in `apps/api/src/isolation.rs`. The documentation check reads paths from source lines starting `.route("`, so never write that in a comment.

## Coding conventions

- Money: integer minor units (`BIGINT`) plus `CHAR(3)` currency. Never floating point.
- Time: `timestamptz` in UTC; display in Africa/Lusaka. In a command, capture one instant with `clock_timestamp()` after taking locks and use it for every time check. Never use `now()` in a check.
- Commands: insert the command key first, then a savepoint. Business refusals roll back to the savepoint and are stored, so a retry returns the same refusal. Serialization failures, deadlocks, timeouts and connection loss roll back the whole transaction. A lost connection is an unknown outcome: check the command key.
- State machines are Rust enums with exhaustive transitions, backed by database triggers that reject illegal transitions.
- Time-based policy is a series of immutable start-dated rows; scheduled rows can be cancelled before they start.
- Concurrency, role and transaction tests run against real PostgreSQL with the real roles, not mocks.
- Config tests pass values through `Env` (a `HashMap`), never `std::env::set_var`.
- SQLx 0.9 accepts only `&'static str` SQL (use `concat!` or `macro_rules!`); `AssertSqlSafe` is a deliberate, reviewable exception.

## Open decisions: do not assume an answer

Safe defaults in brackets. Decided items and exactly how much of each is built are in [build-status.md](docs/engineering/build-status.md); the full register is 06 §6 and 01 §9.

- **Still Open, Phases 1–4:** V29 sale completion and cash semantics [04 retail defaults] · DEC-37 till and cash rules [no rounding; supervisor approval for every refund and variance] · V26 pilot · V27 ledger scope [no posting] · D-13 file store [no persistent uploads; file-like output is streamed] · V21 migration stream [forward-only] · V3 fuel litres · V30 changing an organization's product [not supported] · V31 fuel corrections after tender [void only before tender] · V32 Restaurant guests' web app: decided 31 Dec 2026; its API built 2 Jan 2027, migration `20270104000007` approved by Mwapsam 2 Jan 2027; web framework open [`off` in every branch until an Owner or Manager switches it on; paying in it waits for G5] · the rest of V17/G2 offline sync [online only] · V23's exempt or zero-rated items and per-product rates [not built] · V24's legal basis for customer data (pilot-entry item) · an iOS client · ADR-016 web frameworks.
- **Decided (details in build-status.md):** V1, V2, V4a, V4b, V5, V20, V23, V24, V25, U6, DEC-31, ADR-017, V28's offline part, part of V17, N1 for POS cash refunds, ADR-018 (PIN), U6 amended (stock per branch; built 1 Jan 2027), part of DEC-37, V33 (menu groups and dish choices; built 31 Dec 2026).
- **Phase 5 only:** N13 one vocabulary for payment states and refund vs reversal (use 00's state names until then) · N1 for provider refunds · SM, DEC-18, V6–V16, V18, V19 settlement and payouts · DEC-34 collecting during KYB review [off] · DEC-35 limits · DEC-23 approval thresholds · DEC-01 chart of accounts · C2, C3 · DEC-27 direct MTN vs aggregator · MTN refund API support. MTN Zambia's contract is confirmed in writing, never assumed from generic MoMo documentation.
