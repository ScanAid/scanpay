# Scanpay

Scanpay is a Zambia-first **POS platform** with four products on one foundation: **Retail** first, then **Restaurant**, **Fuel** and **Transit** (V1, decided 15 Dec 2026, amended 17 Dec 2026). Each organization runs exactly one product, and each product has its own transaction lifecycle, built as an independently bounded module inside the `retail` domain. The amended specs are Proposed until the 01–06 review, and the amendment authorises no Phase 4 implementation, no migration and no change to Phase 1. It is **provider-agnostic**: the POS must be a useful, complete product even if no payment provider ever integrates with it (V22). Payment integrations (MTN first, then Airtel, then Zamtel) are Phase 5. Chat, invoicing, status posts and calls are deferred but stay in the specs. This is a greenfield rebuild: no legacy code, schema or data is carried forward.

**This repo is the backend only**: APIs, the worker and migrations. Cashier and business clients live in separate repos and depend only on the published API contracts (05). State every requirement here as what the API guarantees, never as screen or device behaviour.

> Regulatory position (verbatim in 01, 06 and here): Scanpay is POS software. During Phases 1–4, Scanpay does not initiate payment transactions, receive or hold customer funds. Before any Phase 5 payment integration is enabled beyond sandbox, written legal confirmation and the relevant provider approvals are required.

## Project status (read first)

- **Pre-development.** The specifications exist; the code is a Phase 0 skeleton: a `/health` API, validated startup config (`crates/config`), validated value types (`crates/types`: use these, don't write new money or phone types), telemetry startup (`crates/telemetry`), database startup (`crates/infra/db`), the transaction crate (`crates/tx`: `ReadTx`, `authenticate`, and `CommandTx` for commands before an organization exists), retail's pure sale logic, and otherwise empty domain and infra crates. The only tables are shared's: `organizations`, `audit_records`, `outbox_events`, `organization_v1` (migration `20261217000010`; self-review approved by Mwapsam 17 Dec 2026, merges once CI passes on the pull request), and users, identifiers, credentials, sessions and OTP challenges with the `shared_auth` lookup functions (`20261217000011`; self-review approved by Mwapsam 17 Dec 2026, merges once CI passes on the pull request), and `command_keys` (`20261217000012`, one table with two scopes; self-review approved by Mwapsam 17 Dec 2026, merges once CI passes on the pull request). Then `20261217000013` (policies and `organization_v1` read the context through `nullif`, so a reset context matches nothing instead of raising; self-review approved by Mwapsam 17 Dec 2026, merges once CI passes on the pull request) and `20261217000014` (`request_otp` with per-phone OTP limits; self-review approved by Mwapsam 17 Dec 2026, merges once CI passes on the pull request). The first command, shared's `create_organization`, is built test first, with its endpoint `POST /v1/organizations` (18 Dec 2026). organization's first tables are `20261218000000`: memberships and their transitions, the access head, DEC-31's roles and permissions as reference data, command keys and the `member_permissions_v1` contract view (self-review approved by Mwapsam 18 Dec 2026, merges once CI passes on the pull request), with `activate_founding_membership`, a system command keyed by the `organization.created` event id on the new runner `CommandTx::run_system`; the worker's outbox dispatcher delivers it (18 Dec 2026; with `20261218000001`, outbox `next_attempt_at`, self-review approved by Mwapsam 18 Dec 2026, merges once CI passes on the pull request), so a new organization gets its founder as Owner. Member command authorization (`CommandTx::run_member`) is built, with `20261218000002` (organization's producer reads `member_permissions_v1`; self-review approved by Mwapsam 18 Dec 2026, merges once CI passes on the pull request). The sign-in endpoints (`POST /v1/auth/otp`, `/v1/auth/otp/verify`, `/v1/sessions/refresh`) and `POST /v1/sessions/organization` (`select_organization`, no idempotency key) are built test first; sign-in codes go by SMS through Africa's Talking when `AFRICAS_TALKING_API_KEY` and `AFRICAS_TALKING_USERNAME` are set (owner, 18 Dec 2026; username `sandbox` is the sandbox, refused in production; any other username is that live app, so going live is configuration only), and with no sender the OTP endpoint answers `503 otp_unavailable`. Phase 1's POS slices follow, one per turn (owner, 18 Dec 2026): first **tills** (`20261218000003`, retail's command keys and `tills`, self-review approved by Mwapsam 18 Dec 2026, merges once CI passes on the pull request; `POST`/`GET /v1/tills`), then **device enrollment** (`20261218000004` `retail.till_v1` and `20261218000005` devices, codes and `shared.enroll_device`, self-reviews approved by Mwapsam 18 Dec 2026, merge once CI passes on the pull request; `POST /v1/device-enrollment-codes`, `POST`/`GET /v1/devices`, `DELETE /v1/devices/{id}`), then **till and cashier sessions** (`20261218000006` retail till sessions, counts and cash movements, and `20261218000007` cashier sessions and `shared.cashier_by_token`, self-reviews approved by Mwapsam 18 Dec 2026, merge once CI passes on the pull request; `POST /v1/devices/{id}/challenges`, `POST`/`DELETE /v1/cashier-sessions`, `POST /v1/tills/{id}/sessions`, `POST /v1/till-sessions/{id}/close`, `GET /v1/till-sessions/current`; POS commands run through `CommandTx::run_pos` with the cashier token), then the **product catalogue** (`20261218000008` retail `products` and `product_price_changes`, self-review approved by Mwapsam 18 Dec 2026, merges once CI passes on the pull request; `POST`/`GET /v1/products`, `PATCH /v1/products/{id}`; a till terminal reads it with its cashier token), then **cash sales** (`20261218000009` retail `pos_sales`, `sale_lines`, `tenders`, `receipts` and sale cash movements, self-review approved by Mwapsam 18 Dec 2026, merges once CI passes on the pull request; `POST /v1/sales`, `POST /v1/sales/{id}/tenders` (completes the sale and issues its receipt number), `POST /v1/sales/{id}/void`, `GET /v1/sales/{id}`; a till session can't close with open sales), then **receipts and reprints** (`20261218000010` retail `receipt_reprints`, `receipts.reprint_count` and the sales-list indexes, self-review approved by Mwapsam 18 Dec 2026, merges once CI passes on the pull request; `GET /v1/receipts/{number}`, `POST /v1/receipts/{number}/reprints` (at a till, numbered per receipt), `GET /v1/sales`), with V4a decided (the catalogue is retail's) and U6 and ADR-018 kept at their safe defaults. Then Phase 1's remaining items (19 Dec 2026, every recommended option chosen by Mwapsam): **the team** (`20261219000001` shared `user_identifiers_v1`, `20261219000002` organization `invitations`; invite by phone, the invitee accepts; `/v1/invitations`, `/v1/me/invitations`, `/v1/members`), **cashier-session management** (`20261219000000`; `GET /v1/cashier-sessions`, `POST /v1/cashier-sessions/{id}/revoke`; a membership change ends the member's sessions through a worker consumer, not the same transaction) and **cash-up variance approval** (`20261219000003` workflow `approval_requests`, `20261219000004` retail `variance_approval_ref`; `/v1/approvals`; workflow brought into Phase 1 for this only). These five migrations' self-reviews were approved by Mwapsam 19 Dec 2026; they merge once CI passes on the pull request. U6 stays Open; G0's end-to-end staging proof passed on 19 Dec 2026, accepted by Mwapsam (`docs/engineering/g0-staging-run-2026-12-19.md`; not independently reviewed); G0 itself has not passed, because its other criteria (06 §4) still need their evidence accepted. Request limits per user, per terminal and per organization are built (19 Dec 2026; `apps/api/src/limits.rs`, counted in each API process's memory; quotas 120, 120 and 1,200 a minute, accepted by Mwapsam 19 Dec 2026), and sign-in, verification and refresh per client address (19 Dec 2026; quotas 30, 60 and 120 in ten minutes, accepted by Mwapsam 19 Dec 2026; the client address comes from `API_TRUSTED_PROXIES`, `apps/api/src/client.rs`). Baseline latency measurement has started (19 Dec 2026): `apps/loadgen` is a load-generator tool, not a deployed binary (the image builds only `api`, `worker` and `migrate`); the staging baseline passed and was accepted by Mwapsam as engineering lead (19 Dec 2026; `docs/engineering/performance-baseline.md`), with provisional end-to-end latency targets (p95 ≤ 750 ms for create, tender and receipt read; ≤ 900 ms for the owner's sales list); capacity, endurance and network-condition tests are deferred, and clients must reuse connections and ask for compression (05 §4). Nothing is verified yet. Local development connects as `scanpay_app` (ADR-017); the binaries refuse a superuser everywhere (see Open decisions: database role layout).
- **No freeze gate; rule OPEN-CODE instead** (freeze process removed by the owner, 15 Dec 2026). Code and tables may be built for any domain designed in 04, but an **Open** decision is never coded as if decided: either the behaviour is not built, or it is built with its documented safe default behind configuration and a test proving that default. A table whose shape depends on an Open decision waits for it. Each domain README lists its Open decisions and the code they block. Under the temporary solo-development rule (06 §2A condition 8; expires at G1 at the latest), while there is one engineer a migration merges with Mwapsam's explicit approval, a completed `docs/engineering/migration-self-review.md` checklist, green CI including the real-role PostgreSQL tests, and an entry in `docs/engineering/solo-migration-register.md`; an independent PostgreSQL and security review of the register and ADR-017 is a G1 exit criterion. Once a second engineer joins, every migration needs their approving review. Tests, linters and security checks must pass before any merge; there are no direct pushes to `main`; **AI tools never commit or push to GitHub**: leave changes in the working copy for a person to commit (owner, 17 Dec 2026; `docs/engineering/branch-protection.md`).
- **Approval of the 17 Dec 2026 documentation rewrite implies no implementation.** Building starts only when the Phase 1 entry conditions in 06 §2A are met: 00 updated (CR-00-01), external owners named, DEC-31 and ADR-017 decided (independently), the shared-domain specification written in 04 §8.0 and reviewed, 01–06 reviewed as a set, then the specs accepted and Phase 1 authorised as two separate decisions. V4a blocks only the product tables. Migration review is a required approval (branch protection and a code-owner rule for `migrations/`), configured before the first migration.
- **Phase 1 authorised by owner override (17 Dec 2026)**, before entry conditions 3–6 were met (06 decision log). DEC-31 and ADR-017 were then decided by the owner the same day (`docs/decisions/2026-12-17-ADR-017-DEC-31-options.md`; ADR-017's engineering-lead and security review is still owed). Mwapsam's owner review of 04 §8.0 and 05 §4 is done (17 Dec 2026; not independent), which meets condition 5 for building; R-04 to R-11 were decided the same day (every recommended option; `docs/decisions/2026-12-17-R-04-R-11-options.md`), and the independent review of 04 §8.0 and 05 §4 is a G1 exit criterion. The 01–06 review is still Open. Also decided 17 Dec 2026: R-01 (the organization is bound to the session by `select_organization`; commands carry no organization id) and TX-12 item 1 (`CommandTx`/`ReadTx` in a small dedicated crate that never depends on `crates/infra/*`; started as `crates/tx`, `ReadTx` built test first). ADR-017's role bootstrap is built (`ops/postgres/bootstrap.sql`, `docs/runbooks/database-roles.md`, gate tests in `crates/infra/db/tests/roles.rs`), with one migration per domain creating its empty schema; they merge under the solo-development rule (condition 8, revised 17 Dec 2026), with the self-review approved by Mwapsam (17 Dec 2026); they merge once CI passes on the pull request.
- **Building starts with Phase 1, POS core** (06 §2A): business accounts, branches, users, roles, tills and devices, sessions, the minimum product catalogue, cash-only sales, voids before tender, receipts and reprints. Phase 2 retail operations, Phase 3 reliability (offline), Phase 4 industry products (Restaurant, then Fuel, then Transit), Phase 5 payment integrations. Nothing unlocks automatically when a phase begins: each capability waits for its decision and its tests.
- **No Scanpay-initiated or Scanpay-held money before G5.** Merchants may pilot the POS with cash after G1 (V26, Proposed); Scanpay never touches that money. Non-cash tenders recorded by a cashier wait for V25.
- **Status words mean specific things.** Proposed = recommended, awaiting approval. Open = needs a named owner's decision. Accepted = approved. Verified = proven by passing tests and independently reviewed. Never mark anything Verified because code or docs exist.

## Documents

The six pre-development documents are in `docs/` (check that folder for exact filenames). Read the relevant one before changing behaviour in its area.

| # | Document | Governs |
| --- | --- | --- |
| 01 | Product Requirements Document | What the product must do: capability areas, requirement IDs (PAY, LED, USR, KYC, TEAM, ELG, APR, CNV, RFD, POS, REC, STS, SUP…), gates G0–G5 |
| 02 | Application Flow | Every journey step by step, including failure and recovery; the state and label mapping table |
| 03 | Design Brief | Brand, UX rules, payment status labels and copy, accessibility; points to the approved UI |
| 04 | Backend Schema | Data model by domain: payment and ledger tables, invariants I1–I11, module-to-domain mapping, design-level specs for each domain |
| 05 | Technical Requirements Document | Rust architecture, API and idempotency rules, provider integration, security, tenant isolation, operations, ADRs |
| 06 | Implementation Plan | Phases 1–5, architecture design and verification gates, G0–G5 exit criteria, test matrix, decision and open-decision registers |

Related documents, held outside this repo (Claude Docs):

- **00 Product and Financial Integrity Contract** governs 01–06: payment states, commit boundary (T1–T4), provider failure matrix (F1–F15), evidence rules, invariants. Where a document disagrees with 00, 00 wins until changed. **00 v1.3 (17 Dec 2026)** follows the POS-first direction: GD-1 amended (POS first, multi-provider payments in Phase 5), GD-2 superseded, the regulatory position, POS tender origins (§2.10), cash refunds, and the new gate meanings and merchant pilot (§8), through CR-00-01 (`docs/change-requests/`). 00 numbers its own rules R1–R8 (its invariants are I1–I11); the R1–R10 below are Baseline 2.0's.
- **Architecture Baseline 2.0**: the ten domains, ownership, events, permissions, full decision register (§15) and freeze gates (§16, now removed in this repo; listed for its owner).
- **Organization Draft 0.4** (chunk 2) and **Workflow Draft 0.3** (chunk 4): the reference level of detail for every domain draft.
- **Shared draft 0.7** (chunk 1): superseded by the repo specs on 17 Dec 2026; its text was never available. The shared domain (identity, devices, sessions, organizations, branches, documents, audit, outbox, jobs) is to be specified in 04 and must meet CR-1 to CR-11 (Baseline 2.0 §10.5). Writing and reviewing it is Phase 1 entry condition 5 (04 §8.0); until then the shared tables are not built, and superseding 0.7 does not by itself resolve the dependency.

If two documents conflict, do not pick one silently. Point out the conflict and which document governs.

## Stack

- Backend: Rust modular monolith (Tokio, Axum, SQLx proposed). API and worker processes.
- Database: PostgreSQL, self-managed by Scanpay, one schema per domain.
- Clients (separate repos, not here): mobile and tablet in React Native with Expo; web business workspace and operations console frameworks undecided (ADR-016).
- Hosting: Infratel Zambia (confirmation pending).
- Only the backend talks to MTN, SMS and KYB providers; clients never hold provider credentials.

## Repository layout

- `apps/api`, `apps/worker`, `apps/migrate`: the three binaries (05 §1). Keep handlers thin; logic lives in domain crates.
- `crates/domains/<domain>`: one crate per domain (`scanpay-<domain>`). `src/domain/` is pure logic with no I/O; `src/db/` touches only that domain's schema. Each README states the chunk, its phase and its Open decisions with the code each one blocks; update it when a decision lands.
- `crates/infra/<service>`: clients for external services (`mtn-momo`, `provider-sim`, `sms`, `storage`, `push`) and `db` (pool, role check, migrations). No business rules, no domain tables.
- `crates/tx` (`scanpay-tx`): the transaction primitives (05 §4). The only way domain code reaches PostgreSQL; the only crate that may set the role or tenant context (checked by its `tests/boundaries.rs`). `ReadTx`, `authenticate`, `CommandTx::run_before_organization` (for `create_organization`), `CommandTx::run_member` (member commands, authorized inside the transaction against `organization.member_permissions_v1`; 18 Dec 2026) and `CommandTx::run_system` (system commands keyed by the triggering event) are built, and POS commands through `authenticate_cashier`, `CommandTx::run_pos` and `ReadTx::begin_pos` (cashier session and device checked inside the transaction; 18 Dec 2026). Its `testing` module (feature `test-support`) gives other crates' tests a migrated database and a `scanpay_app` pool, since only this crate may set roles.
- `crates/types` (`scanpay-types`): validated value types — `Money`, `Currency`, `PhoneE164`, `IdempotencyKey`, `OrganizationId`, `new_id()`. Parse at the edge and pass these types inward; never raw strings or floats.
- `crates/config` (`scanpay-config`): startup configuration. `Env` is where values come from (the process, or a `HashMap` in tests); `DbConfig` is the database settings; `Deployment` is `SCANPAY_ENV` (`local`, `dev`, `staging`, `production`). No output of its own. Every problem is reported together; secrets never appear in messages, and `DbConfig`'s `Debug` shows host, port, database and pool size only, never the user or password.
- `crates/telemetry` (`scanpay-telemetry`): logging, span export and the startup sequence. It is the only place that decides where logs go; libraries emit events and never configure a subscriber.

## Startup sequence

Every binary's `main` is synchronous and does exactly this:

```rust
const SERVICE: Service = Service { name: "scanpay-api", version: env!("CARGO_PKG_VERSION") };
let (config, telemetry) = match scanpay_telemetry::start(SERVICE, ApiConfig::from_env) { … };
scanpay_telemetry::run(telemetry, run(config))
```

1. **Load `./.env`** (working directory only; parent directories are never searched). A missing file is normal. A malformed or unreadable one is a configuration problem: dotenvy stops at the bad line, so later variables would silently go unset. Its problem is held, not lost, until logging exists.
2. **Install logging once** from `RUST_LOG`, `LOG_FORMAT` and `OTEL_EXPORTER_OTLP_ENDPOINT`. There is no bootstrap logger and no reinstall: nothing is logged before this point, and `tracing` allows one global subscriber. Then log `starting` with the service name and version.
3. **Build config** (`Env` → `ApiConfig`, `DbConfig`).
4. **Any problem from 1–3** (including invalid logging settings): log each one as an `error`, exit 1.
5. **Async work**, inside `scanpay_telemetry::run`, which builds the runtime. Each binary wraps its work in `scanpay_db::with_pool`, which connects, runs it, and closes the pool on every path:
   - `api`: connect (refuse a superuser or BYPASSRLS role, always) → refuse a role that owns, or is a member of a role that owns, a schema or table (ADR-017) → check the schema is current → bind → serve.
   - `worker`: connect → the same ownership check → check the schema → deliver due outbox events to their consumers until shutdown, finishing the event in hand (jobs, once they exist).
   - `migrate`: connect → apply forward-only migrations → exit.
6. **Shutdown:** Ctrl-C or SIGTERM stops new connections, in-flight requests finish, the pool closes, the runtime stops, and only then is telemetry dropped, flushing exported spans outside the runtime. Do not leave an outbox row half-dispatched on a normal shutdown. Every step is bounded, so the whole sequence fits inside the usual 30 s before SIGKILL: in-flight requests 15 s (then dropped), pool close 3 s, runtime stop 2 s, span flush 5 s. A dropped request's open transaction is rolled back by PostgreSQL; its outcome is unknown to the caller, who retries with the same idempotency key.

Migrations are applied only by `apps/migrate`. The API and worker refuse to start if any embedded migration is not applied, failed part-way, or was changed after it was applied; a database with migrations the build does not know is newer than the build and only warned about. `migrate` creates sqlx's bookkeeping table `public._sqlx_migrations` on first run; it is not a domain table. Build commit and time join `Service` once CI supplies them.

## Logging and tracing

- Output goes through `tracing` only; `print!`/`eprint!` are denied by workspace lints. Libraries emit events; only `scanpay-telemetry` decides where they go.
- Spans record chosen fields only (`#[instrument(skip_all)]` or `info_span!` with explicit fields). Never put secrets, tokens, OTPs, PINs or personal data (phone numbers, names) in fields or messages.
- HTTP requests carry an `x-request-id` on an `http.request` span (method, path, `request_id`); never log headers or bodies. Each request span is a trace root, so every request is its own trace; the process-long `service` span covers only startup, the binary's own work and shutdown. A caller's id is kept only if it is a single header of 1–128 characters from `[A-Za-z0-9._-]`; otherwise it is replaced with a new UUID, so a caller cannot inject newlines or bulk into every log line.
- Audit records go to the `shared` audit table, not to logs. Logs are not evidence. A future `security` target is for genuine security signals (authentication failures, role escalation, RLS violations), never a substitute for the audit table (R9).
- Database connection failures are logged by kind and SQLSTATE only (e.g. 28P01 wrong password), never the server's message, which names the user.
- Pure validators in `crates/types` are not instrumented: hot paths, and their inputs are personal data.
- OpenTelemetry (05 §1): spans are exported over OTLP/HTTP when `OTEL_EXPORTER_OTLP_ENDPOINT` is set (`http://` or `https://`), with `service.name` and `service.version`; nothing is exported otherwise. The value is trimmed and validated at startup and passed to the exporter explicitly (`<endpoint>/v1/traces`), so it never reads a different raw value; `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT` is refused if set. Which collector is a deployment decision. Span fields leave the process when export is on, so the no-secrets, no-personal-data rule applies to them too.

### Defaults, filtering and formats

- **`RUST_LOG` default when unset:** `info,sqlx=warn,hyper=warn,tower=warn,tower_http=info`. `tower_http=info` is required, not redundant: directive targets match by plain string prefix, so `tower=warn` alone would also silence request logs (tested in `scanpay-telemetry`). Production must not default to `debug` or `trace`.
- **Targets are module paths.** Per-crate filtering is done with directives, e.g. `RUST_LOG=info,scanpay_payments=debug,scanpay_workflow=info`. No separate logger objects and no per-crate subscribers; target filtering replaces the "sub-logger" pattern. Pre-MVP no extra targets exist because no domain crate has logic yet; once they do, per-crate directives are the intended way to raise detail.
- **`LOG_FORMAT` values:** `text` (default when unset) or `json`. Production must set `LOG_FORMAT=json` explicitly. Any other value is a configuration problem: the binary logs it and exits 1, as for an invalid `RUST_LOG`.
- **No field values in messages that duplicate span fields.** Redaction is the emitter's responsibility; the subscriber does not redact.

### Trace and event conventions

- **Commands** emit `info!` with `command_key`, `aggregate_id`, `organization_id` (id only, not name) and `outcome`. Business refusals are `info!` with `refusal = <code>`; unexpected errors are `error!`.
- **State transitions** emit `info!` with `from`, `to`, and the aggregate id. No payloads.
- **Provider calls** are spans named `provider.<provider>.<operation>` carrying `provider`, `operation`, `idempotency_key`. No request or response bodies, no phone numbers, no MSISDNs.
- **Detailed flow inside a domain** uses `trace!` (or a `debug!` for branch-level decisions worth keeping at info+ in local runs). Hot paths do not emit per-item events at `info`.
- **HTTP request spans** are named `http.request` and carry `method`, `path` and `request_id` (the `x-request-id` value). The command span carries the command key, so logs join to the idempotency record.
- **Callback and polling paths** must not log per-attempt at `info`. Use `debug!`/`trace!` for retries and duplicate callbacks; R6 (harmless duplicates) is exactly the case where noisy logs would otherwise drown the signal.
- **Sampling/rate limiting:** none by default. If a path is too noisy, lower its target to `debug`; do not add a bespoke sampler.

## `spikes/`

- Throwaway spikes, outside the workspace, on disposable databases or provider sandboxes.
- Findings are recorded in `docs/findings/`, then carried into the chunk draft, 05 or an ADR; only then is the spike deleted.
- Spike code is never reused. The 21 Oct PostgreSQL spike was carried into Organization 0.4 and Workflow 0.3 and deleted. `spikes/momo-sandbox/` is active (Phase 5 input; see `spikes/README.md`).

## `migrations/`

One stream, `<timestamp>_<domain>_<description>.sql`, applied only by `apps/migrate`. Strictly forward-only until V21 is decided (Open: resettable until G5 is recommended). Roles are created outside migrations: the compose init script locally, a runbook on servers (ADR-017 A5); migrations hold only grants and ownership within schemas. Every migration follows condition 8: the solo-development rule until a second engineer joins or G1, then a second-engineer review.

## `docs/`

The six specifications; `docs/api/` for the API contract (`openapi.yaml`, kept in step with the routes by a test; update it with every endpoint; served as Swagger UI at `/docs` in local and dev) and the local testing guide; `docs/adr/` for ADRs; `docs/providers/` for written provider confirmations; `docs/runbooks/` for operational runbooks; `docs/findings/` for spike results.

## SQLx

The SQLx version is set by ADR. The current draft proposes 0.9. When that version is in use:

- 0.9 accepts only `&'static str` SQL.
- Wrapping a built string in `AssertSqlSafe` is a deliberate, reviewable exception, never a habit.
- Confirm the details against the SQLx release notes when the ADR is accepted; do not carry version-specific rules forward by memory.

A crate depends on another domain only through its published commands, events or contract views. Shared versions and lints live in the root `Cargo.toml`.

## Architecture rules

- **Ten domains:** shared, organization, workflow, messaging, commerce, payments, retail, finance, notifications, support. Reporting is read models, not a domain. Do not add domains such as communication, growth or services, or a domain per industry.
- **Industry modules (04 §8.4):** each industry is an independently bounded module within the retail domain. It owns its transaction tables, lifecycle, commands, refusal codes and operational metrics. Introducing another industry requires a new module; it must not extend or modify an existing industry's transaction lifecycle. Shared infrastructure (tills, cash movements, tenders, receipts) is accessed through documented contracts. `sale.rs` is the Retail lifecycle only, not a base for the others. Every Phase 4 command checks the organization's product on the server (`product_not_enabled`).
- **One writer:** each table belongs to one domain's schema and producer role. No domain writes another's tables. No cross-schema foreign keys; other domains are read only through named read-only contract views.
- **Events:** written to the outbox in the same transaction as the change; delivered at least once; consumers deduplicate by event id and order by aggregate version.
- **Approvals** live in `workflow`. An approval authorizes one exact command once; the owning domain rechecks and executes it. Approval never means money moved.
- **Tenant isolation:** `organization_id` on every business row; `SET LOCAL app.organization_id` after authorization; row-level security forced on every table; permission checked on the server for every command.

### `shared` vs `organization` boundary

The `shared` domain covers identity, organizations, documents, audit and outbox (specification: 04 §8.0, Draft 0.1, Proposed and not reviewed; draft 0.7 is superseded). The `organization` domain covers business profile and settings. The `organizations` entity is written by `shared`, and the `organization` domain reads it through a `shared` contract view. Memberships and role assignment are written by `organization` (04 §1 mapping; Organization 0.4 §3), and `shared` and every other domain read them through `organization`'s membership contract view (corrected 17 Dec 2026). Do not create a second organization entity, and do not write `shared` tables from `organization` or vice versa. The precise split for staff roles is settled in the chunk drafts; until then, keep new columns in the domain that already owns the table.

## Financial invariants (non-negotiable)

Numbered as in Architecture Baseline 2.0. 00 has its own eight rules, R1–R8, with different numbers: say which document you cite.

- **R1 Silence never settles.** A timeout, missing callback or unknown answer is never paid or failed. A callback is a hint; only a provider query (or an approved operator resolution) decides.
- **R2 One payment per thing.** One open payment request per invoice; one provider-backed tender per sale (recorded tenders are not limited by R2; decided 17 Dec 2026); idempotency key stored before every provider call; a retry inquires, never resubmits.
- **R3 Nothing is edited.** Corrections are new records: reversing journals, adjustments, refunds. Issued invoices are never edited.
- **R4 Approval is not settlement.**
- **R5 Finance posts only verified amounts**, from `payment.verified`, `refund.verified` and `payment.reversed`, once per source event.
- **R6 Late and duplicate provider answers are harmless.**
- **R7 Two people for sensitive actions;** nobody approves their own request.
- **R8 Organization isolation** on every read and write.
- **R9 Sensitive actions are audited** with actor, session, reason and outcome.
- **R10 Collection fails closed:** no eligibility decision, an active restriction, or no defined limit policy means no payment request.

> **Vocabulary note (N13 is Open).** `payment.verified`, `refund.verified` and `payment.reversed` are placeholder event names used to state R5. The final state and event vocabulary is decided by N13; when it lands, rename these in code, docs and contract views together. Do not use the placeholder names as evidence that the refund-vs-reversal question is settled.

## Engineering principles (always; owner, 17 Dec 2026)

- **TDD is mandatory.** Red → green → refactor: write a failing test, watch it fail, write the minimum code to pass, then refactor with the tests green. No production code without a failing test that demanded it; a change that adds behaviour without a test is refused in review. Requirement IDs go on acceptance and API tests (for example `pos_01_sale_completes_only_when_fully_paid`) or on the test module; low-level unit tests use plain descriptive names. Every API endpoint gets tests, written before the handler, for success, each refusal code, idempotent retry, same key with a different body, a cross-organization denial and a permission denial. Tests are never skipped or ignored to make CI green.
- **SOLID, applied to Rust.** Single responsibility: a handler only parses, authorises and calls the domain; a `src/db/` module touches only its own schema. Open/closed: new industries and providers are new modules or adapters, not edits to the sales engine. Liskov: every implementation of a trait passes the same contract test suite. Interface segregation: small, role-specific traits (reader separate from writer), no "god" repositories. Dependency inversion: domain logic depends on traits it defines; infrastructure implements them; domain crates never depend on `crates/infra/*`.
- **KISS and YAGNI.** The simplest design that meets the requirement and its invariants. No speculative abstraction, framework or configuration. Plain functions and enums before traits; a trait only with two real implementations or a needed test seam (so `PaymentProvider` arrives in Phase 5, not before). Explicit over clever; comments only for the non-obvious why.
- See also `docs/ENGINEERING_PHILOSOPHY.md` and `docs/engineering/verification.md`.

## API rules (05)

- **Secure:** authenticate, then check permission on the server for every command; the organization comes from the authenticated session, never the request body; RLS forced (R8) with a cross-organization test on every endpoint; parse inputs at the edge into `crates/types`; no personal data in logs; rate limits per device and organization; sensitive commands audited in `shared` (R9).
- **Correct under retries:** every write takes an idempotency key (the device-generated sale id is the sale's key); same key and body returns the stored result, same key with a different body is refused; the server recomputes totals, tax and change and never trusts client figures.
- **Efficient:** cursor pagination with bounded pages; reports from read models; a sale is two requests, each one transaction: create it open with its lines, then tender it (CR-V20).
- **The API contract is a first-class deliverable**, kept in this repo and in step with 02: schemas, auth and permission, success and refusal codes, idempotency, pagination, retries, conflicts, versioning. Contract tests are written first. In tests, `crate::app` checks every response from a documented operation against `docs/api/openapi.yaml` (`apps/api/src/contract.rs`), so a refusal code, status or field missing from the document fails the test that produced it; a new operation also needs a step in `apps/api/src/contract_walk.rs`.

## Coding conventions

- Money: integer minor units (`BIGINT`) plus `CHAR(3)` currency. Never floating point.
- Time: `timestamptz` in UTC; display in Africa/Lusaka. In a command, capture one evaluation instant with `clock_timestamp()` after taking locks and use it for every time check. Never use `now()` in a check: it is fixed at transaction start.
- Commands: insert the command key first, then a savepoint. Business refusals roll back to the savepoint and are stored, so a retry returns the same refusal. Serialization failures, deadlocks, timeouts and connection loss roll back the whole transaction (Organization 0.4 §3.8).
- A lost connection is an unknown outcome. Check the command key; never assume rollback.
- State machines are Rust enums with exhaustive transitions, backed by database triggers that reject illegal transitions.
- Time-based policy (eligibility, restrictions, limits, settlement accounts) is a series of immutable start-dated rows; scheduled rows can be cancelled before they start; rows never close or restore one another.
- Tests that involve concurrency, roles or transactions run against real PostgreSQL with the real roles, not mocks.
- Config tests pass values through `Env` (a `HashMap`), never by changing the process environment: `std::env::set_var` is `unsafe` in edition 2024 (and `unsafe_code` is forbidden) and races between parallel tests. sqlx still reads `PG*` from the real environment while parsing a URL, but the URL must spell out every value the tests assert on and the URL always wins, so outcomes do not depend on the shell.

## Open decisions: do not assume an answer

These are Open until a named owner signs them off (full register: 06 §6 and 01 §9; Baseline 2.0 §15 still holds the older register). Code and docs must keep them visible, not settle them by implementation (OPEN-CODE).

**Phases 1–4** (safe default in brackets): **V4a** catalogue owner (decided 18 Dec 2026: retail) · **V4b** inventory owner, Phase 2 · **V20** void policy (decided 17 Dec 2026, CR-V20: sales are created open, completed by their tender, or voided while open with a reason) · **V29** sale completion and cash semantics [04 retail defaults] · **V23** sales tax [prices as entered, no tax breakdown] · **V24** customer records [walk-in only] · **V25** recording non-cash tenders [cash only, pilot included] · **V28** receipt numbering, before Phase 3 [server-issued, organization-unique] · **V17** offline sync, before Phase 3 [online only] · **U6** branches · **DEC-31** roles (decided 17 Dec 2026: Owner, Manager, Finance, Cashier, Viewer; permissions in 05 §2) · **DEC-37** till and cash rules [no rounding; supervisor approval for every refund and variance] · **V26** pilot · **V27** ledger scope before Phase 5 [no posting] · **D-13** document and file store, before the first feature that stores a file [no persistent uploads, no object-storage code, no temporary file store; file-like output is streamed] · **V21** migration stream [forward-only] · **V2 / V3 / V5** transit ticketing placement, fuel litres, restaurant orders and bills (Phase 4) · **V30** changing an organization's product [not supported] · **V31** fuel corrections after tender [not supported; void only before tender].

**Cross-cutting:**

- **Database role layout: decided** (ADR-017 accepted 17 Dec 2026 by the owner, option B; engineering-lead and security review still owed). `scanpay_owner` and `scanpay_ledger` own everything (NOLOGIN); per-domain `<domain>_producer` and `<domain>_contract` roles; `scanpay_app`, `scanpay_worker` and `scanpay_migrator` log in, one per binary; `shared_auth` for authentication lookups, `shared_dispatcher` and `shared_job_runner` for the worker; PostgreSQL 17 minimum. 00 §5 needs the per-domain roles added. Built 17 Dec 2026: `ops/postgres/bootstrap.sql` creates the roles (never a migration), the compose init script runs it locally, and `docs/runbooks/database-roles.md` covers existing volumes and servers. Local development connects as `scanpay_app`; the role tests need `SCANPAY_TEST_ADMIN_URL` (a superuser URL for a disposable cluster) and run in CI. `DATABASE_ALLOW_PRIVILEGED_ROLE` was removed (17 Dec 2026): every binary refuses a superuser or BYPASSRLS role in every deployment, local included, and config refuses the leftover setting. The API and worker also refuse a login role that owns, or is a member of a role that owns, a schema or table (`scanpay_db::check_runtime_role`).

**Phase 5 only** (design input in `docs/findings/2026-12-15-payment-settlement-design-notes.md`):

- **N13** One vocabulary for payment states and for refund vs reversal. Until decided, use 00's state names (`uncertain`, `under_review`, `succeeded`…) in code and APIs; 02 has the mapping to UI labels. Event names in R5 are placeholders (see note above).
- **N1** Who approves refunds in a business with a single Owner. Until decided, such requests cannot be created.
- **SM, DEC-18, V6–V16, V18, V19:** settlement model per provider, legal confirmation (V6), MTN approval (V7) and the payout questions. Provider documents received so far are summarised in `docs/providers/` (MTN: unsigned contract template and the platform Open API doc; Zamtel: agreement not fully executed); none is a confirmation.
- **DEC-34** collecting during KYB review — safe default is **off** until decided · **DEC-35** limit values · **DEC-23** approval thresholds and expiry · **DEC-01 / DEC-18** chart of accounts and whether Scanpay holds funds (MTN intended design: held in transit, not operational before V6 + V7) · **C2 / C3** operator resolution, statement lines as evidence · **DEC-27** direct MTN vs aggregator · MTN refund API support.

## Working in this repo

- Before implementing a feature, find its requirement ID in 01, its journey in 02, its tables in 04 and its controls in 05, and check its Open decisions (OPEN-CODE). Then write the failing test first.
- When something needs a decision that isn't recorded, stop and ask, or mark it Open with a recommended option. Don't invent product, finance, compliance or regulatory answers.
- Don't invent provider behaviour. MTN Zambia's contract is confirmed in writing, not assumed from generic MoMo documentation.
- Keep docs and code in step: if a change alters a contract, state machine or table, the matching document needs the same change.