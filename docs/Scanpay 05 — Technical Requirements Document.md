# Scanpay 05 — Technical Requirements Document

Oct 18, 2026 · @TCS · v1.3, 17 Dec 2026

## 1. Architecture and Rust stack

Scanpay is rebuilt as a single Rust modular monolith on PostgreSQL, deployed as two process types (API and workers); this is the simplest design that can guarantee payment correctness, and modules can be split out later if measurements justify it.

**Governed by 00.** The commit boundary (T1–T4), provider failure matrix (F1–F15), state-and-evidence matrix (00 §2.9), stop rules and invariants are defined in the 00 Product and Financial Integrity Contract; this document specifies how the Rust system implements and operates them. Scanpay is a POS platform first, and multi-provider once payments arrive in Phase 5 (00 GD-1, v1.3). 00 v1.3 supersedes the BoZ sandbox pathway of GD-2. This is a greenfield build: a Rust backend (this repo, **backend only**), client apps in separate repos, and Infratel Zambia hosting, with no legacy code, schema or data carried forward (00 GD-3, GD-4).

*Business summary.* One well-structured system is cheaper to build, test and operate than many small services, and it keeps every payment change in one database transaction. Rust is chosen for safety and efficiency; correctness comes from the design, not the language alone.

**Version 1.3 (17 Dec 2026): POS-first, provider-agnostic, backend only.** The first build is the POS (01 §3.16). Its API contract and API rules are in §2, and the retail–payments dependency boundary is in 04 §8.4. Provider integration (§3) is Phase 5. The adapter trait arrives only then, when there are two real implementations. This repo is the backend only. Clients depend on the published API contract, and their security rules (§4, mobile) are listed for the client repos.

### Engineering principles (always applied; owner, 17 Dec 2026)

- **TDD is mandatory.**
  - **Cycle.** Red → green → refactor: write a failing test, watch it fail, write the minimum code to pass, then refactor with the tests green. No production code without a failing test that demanded it; review refuses behaviour without a test.
  - **Test names.** Requirement IDs go on acceptance and API tests (for example `pos_01_sale_completes_only_when_fully_paid`) or on the test module. Unit tests use plain descriptive names.
  - **What runs where.** Pure logic in `src/domain/` is unit-tested without I/O. Database, roles, RLS and concurrency are tested against real PostgreSQL with the real roles.
  - **CI.** CI fails on any failing test, clippy warning or formatting error. No test is skipped or ignored to get a green build.
- **SOLID, applied to Rust.**
  - **Single responsibility:** handlers parse, authorise and call the domain; a `src/db/` module touches only its own schema.
  - **Open/closed:** each industry product (Retail, Restaurant, Fuel, Transit) is an independently bounded module within the retail domain, owning its tables, lifecycle, commands, refusal codes and metrics. A new industry is a new module and never extends or modifies another industry's lifecycle; shared infrastructure is reached through documented contracts (04 §8.4; V1 amended 17 Dec 2026). New providers are new adapters.
  - **Liskov:** every implementation of a trait passes the same contract test suite.
  - **Interface segregation:** small, role-specific traits.
  - **Dependency inversion:** domains define the traits they need, and infrastructure implements them. Domain crates never depend on `crates/infra/*`.
- **KISS and YAGNI.**
  - The simplest design that meets the requirement and its invariants.
  - No speculative abstraction.
  - Plain functions and enums before traits; a trait only with two real implementations or a needed test seam.
  - Explicit over clever.

**Version 1.2 (21 Oct 2026).** The domain architecture is now defined in [Architecture Baseline 2.0](https://claude.ai/artifact/3TaqDBgNAXW9Y8P6cUW3xS), with two domains detailed in [Organization Draft 0.4](https://claude.ai/artifact/K1jPBwUKMcLFrJxCxbaoRF) and [Workflow Draft 0.3](https://claude.ai/artifact/7Re3AyWYUhyf6Z4fjAbE72). This TRD now points to them rather than restating them. Main changes: ten domains with one PostgreSQL schema and one writer each (§7); tenant context, contract views and the evaluation-instant rule (§4); per-domain command keys replacing one platform idempotency table (§2); approvals as their own domain (§7); text conversations moved to G1 (§5); PostgreSQL self-managed by Scanpay (§6). Everything remains Proposed unless marked Decided.

&#91;embedded content: proposed runtime architecture · G1–G3\]

Clients reach the API through the edge; workers make the slow and retryable calls to MTN; every component writes state only through PostgreSQL. Realtime messaging (G2) and calling (G4) add components described in §5.

### Proposed stack (each an ADR to confirm)

| Concern | Proposed choice | Why | Alternative considered |
| --- | --- | --- | --- |
| Async runtime | Tokio | De facto standard; mature ecosystem | async-std (smaller ecosystem) |
| HTTP framework | Axum | Tokio-native, tower middleware, typed extractors | Actix Web |
| Database access | SQLx (compile-time checked SQL) | Explicit SQL for ledger work; no ORM magic in money paths | SeaORM, Diesel |
| Migrations | sqlx-migrate, forward-only, reviewed | Reproducible schema history | Refinery |
| Serialization | serde / serde\_json | Standard | — |
| Outbound HTTP | reqwest with rustls | Timeouts, TLS without OpenSSL | hyper directly |
| Password/passcode hashing | argon2 (Argon2id) | Current recommended KDF | bcrypt |
| Observability | tracing + OpenTelemetry | Structured logs, traces, metrics | log + custom |
| Background jobs | Postgres-backed queue (shared-domain jobs, `SKIP LOCKED`) | No extra infrastructure; transactional enqueue | Redis-based queue |
| Config and secrets | Environment + managed secret store; no secrets in repo | Rotation, audit | — |
| Mobile client | Native Android in Kotlin with Jetpack Compose, built new (decided by Mwapsam 26 Dec 2026, replacing React Native with Expo), **in a separate client repo** (kept in `mobile/`, ignored by this repo); an iOS client is Open | Native platform APIs (keystore, peripherals) for a POS device; typed client generated from the API contract; Gradle build | — |
| Ops console | Separate web app with its own sign-in; framework open. The business web workspace is a second web app; its framework is also open | Internal users only | — |

### Code structure

- Cargo workspace with one crate per Baseline 2.0 domain (shared, organization, workflow, messaging, commerce, payments, retail, finance, notifications, support), each split into pure domain logic and its own database access; infra crates for MTN, SMS, storage and push; `apps/api`, `apps/worker`, `apps/migrate`. A domain crate calls another domain only through that domain's published commands, events or contract views, never its tables.
- Domain crates expose commands and queries; handlers stay thin.
- State machines are Rust enums with exhaustive transition functions; illegal transitions don't compile or return typed errors.
- `#![forbid(unsafe_code)]` in domain crates; `clippy -D warnings` in CI.

## 2. API design, idempotency and versioning

Every state-changing request is idempotent and every response states the true current state; clients never infer outcomes.

### The API contract is a first-class deliverable

The contract is the agreement between this backend and the client apps. It lives in this repo, is reviewed like code, and is kept in step with 02. For every endpoint it defines:
- request and response schemas
- authentication and the permission required
- success codes and every refusal code
- idempotency (same key and body; same key, different body)
- pagination and filtering
- retry guidance
- concurrency and conflict responses
- version compatibility: only additive changes within a version; a breaking change gets a new version with a deprecation window

Contract tests are written first (TDD), and the server must pass them in CI.

### API rules every POS endpoint meets

- **Secure:**
  - Authentication, then a server-side permission check on every command (DEC-31).
  - From Phase 4, a server-side product check on every command: an organization running another product gets `product_not_enabled` (POS-26; 04 §8.4). The product comes from `organization_product_v1`, never from the request.
  - The organization comes from the authenticated session, never from the request body. `SET LOCAL app.organization_id` is set, and RLS is forced (R8).
  - A cross-organization test runs on every endpoint.
  - Inputs are parsed at the edge into `crates/types` values.
  - No personal data in logs or spans.
  - Rate limits per device and per organization, and per user: **built 19 Dec 2026** (§4, Rate limiting).
  - Sensitive commands are audited in `shared` (R9).
- **Correct under retries:**
  - Every write takes an idempotency key; the device-generated sale id is the sale's key.
  - Command key first, then a savepoint; refusals are stored.
  - The server recomputes totals, tax and change and never trusts client figures.
- **Efficient:**
  - Cursor pagination with bounded page sizes.
  - Reports from read models, never from scans of live tables per request. Reporting contracts are product-aware: shared read-model infrastructure, metrics defined by each product, with no retail assumptions imposed on Fuel or Transit.
  - Indexed lookups by organization and branch.
  - A sale is two requests, each one transaction: create it open with its lines, then tender it (CR-V20, approved 17 Dec 2026).

### Conventions

- JSON over HTTPS; resource-oriented REST under `/v1`. Breaking changes require `/v2`; additive changes don't.
- The API contract (OpenAPI) is published to the client teams, with contract tests in CI.
- Errors use a stable shape: `{ "code": "merchant_inactive", "message": "…", "request_id": "…" }`. Codes are documented; messages are not parsed by clients.
- Pagination by cursor, not offset.
- All money as `{ "amount_minor": 125000, "currency": "ZMW" }`.

### Idempotency (PAY-10, PAY-07)

The canonical rule is in 00 §4; every money-moving endpoint implements it the same way.

1. Client sends `Idempotency-Key` (UUID) on every POST that creates or moves something; the app stores it with the pending action so a restart reuses it.
2. Each domain stores the key, a versioned request fingerprint and the outcome in its own `command_keys` table, written first in the same transaction as the effect (Organization 0.4 §3.8 is the reference). A business refusal is stored, so a retry returns the same refusal; an infrastructure failure rolls back everything, key included, so a retry runs afresh.
3. Same key, same fingerprint, finished → the original response with the operation's **current** state.
4. Same key, same fingerprint, still in progress → `202 Accepted` with the operation ID and a status URL; the client polls that URL. No second operation is ever created.
5. Same key, different fingerprint → `409 idempotency_conflict` (R-07, decided 17 Dec 2026).
6. A retry after an uncertain result resumes the existing operation; it never creates a new intent or provider request.
7. Inside the transaction, keys follow "Transaction primitives" TX-7 in §4 (scope, concurrent duplicates, refusal storage).
8. Key retention covers the longest retry, reconciliation and recovery window; the period is open (N12), and a compact key-and-fingerprint record may be kept after the full record is archived so a late retry never creates a new request.

### Phase 1 POS endpoints (illustrative; the contract governs)

**The built endpoints are documented in `docs/api/openapi.yaml`** (OpenAPI 3.1: requests, responses, refusal codes, headers), with a local testing walk-through in `docs/api/README.md` (added 18 Dec 2026, asked for by Mwapsam). A test fails if a mounted route is missing from the document or the document names one that isn't mounted, so it changes with the endpoint. This table stays the design list, including endpoints not built yet.

Every endpoint here is tested, before its handler exists, for:
- success
- each refusal code
- idempotent retry
- same key with a different body
- a cross-organization denial
- a permission denial

| Method and path | Purpose | Permission · idempotency · refusal codes (examples) |
| --- | --- | --- |
| `POST /v1/auth/otp` · `POST /v1/auth/otp/verify` · `POST /v1/sessions/refresh` | Sign-in and sessions | Rate-limited per phone and IP (per IP built 19 Dec 2026: §4, Rate limiting) |
| `POST /v1/organizations` `{legal_name, trading_name?}` | Create an organization; the caller is its founder, named by `organization.created` (CR-3). Built 18 Dec 2026; codes Proposed | Any signed-in user (`Authorization: Bearer`) · `Idempotency-Key`, scoped to the caller (TX-7) · `201 {organization_id}` (a replay returns the same); `401 unauthenticated` (checked first; also a held user, whose token stops authenticating); `400 invalid_idempotency_key`, `invalid_request`, `legal_name_required`, `legal_name_too_long`, `trading_name_too_long`, `name_has_control_character`; `403 user_held` (a hold landing after authentication); `409 idempotency_conflict` · **Decided 27 Dec 2026 (Mwapsam): ScanPay registers businesses.** This command is to become staff-only (`register_business`) and to create a founding claim for the owner's phone instead of making the caller the founder (slice R, `docs/decisions/2026-12-27-android-design-alignment.md`); not built yet, so it is still open to any signed-in user |
| `POST /v1/sessions/organization` `{organization_id}` | Select the organization for the business workspace: checks an active membership and returns a new session bound to it (R-01, decided 17 Dec 2026). Switching organization is another call. Built 18 Dec 2026; codes Proposed | An active member of an active organization (`Authorization: Bearer`) · **no idempotency key** (decided by Mwapsam 18 Dec 2026): a stored key can't replay tokens without storing them, so a retry issues another session; the new session joins the caller's family with its expiry, and the calling session is left as it was · `200` with the sign-in token body plus `organization_id`, `Cache-Control: no-store`; `401 unauthenticated` (checked first); `400 invalid_request`; `403 not_permitted` (not a member, or no such organization: one answer, so existence isn't revealed; also a founder before the worker has activated their membership, who can retry); `403 membership_inactive` (suspended member); `403 organization_inactive` (suspended or closed organization). A refresh of a bound session also returns `organization_id` |
| `POST /v1/device-enrollment-codes` · `POST /v1/devices` · `GET /v1/devices` · `DELETE /v1/devices/{id}` | Issue an enrollment code, enroll a terminal with it, list and revoke devices (shared). **Built 18 Dec 2026** | Issue, list, revoke: Owner, Manager (`device.manage`; issue and revoke are sensitive, so refusals are audited) · key. Enroll: no token, the code is the credential; no key (the same code and public key return the same device) · `till_not_found` (404), `code_invalid`, `code_used`, `code_expired` (401), `device_key_invalid` (400), `device_already_bound`, `already_revoked` (409), `device_not_found` (404), `rate_limited` (429, `Retry-After: 600`). The client address is the TCP peer or, when the peer is one of `API_TRUSTED_PROXIES` (none by default), the first `X-Forwarded-For` entry from the right that isn't a trusted proxy (19 Dec 2026; replaces the single `API_TRUSTED_PROXY`) |
| `POST /v1/invitations` `{phone, role_code}` · `GET /v1/invitations` · `POST /v1/invitations/{id}/revoke` | Invite a phone with a role; the organization's pending invitations; withdraw one (organization; USR, TEAM; decided by Mwapsam 19 Dec 2026: invite by phone, the invitee accepts). **Built 19 Dec 2026** (migrations `20261219000001`–`0002`, self-review approved by Mwapsam 19 Dec 2026) | `team.manage_staff` for a Cashier or Viewer, `team.manage` otherwise (DEC-31); sensitive · key · `invalid_phone`, `invalid_role` (400), `invitation_pending`, `invitation_not_pending` (409, stored), `invitation_not_found` (404), `not_permitted` (403), `step_up_required` (403, stored), `role_change_pending` (409, stored). An Owner or Finance invitation needs the caller's step-up; with two or more active Owners it answers 202 `pending_approval` and is sent once another Owner approves (TEAM-05). Proposed: invitations last 7 days; lists at most 500 |
| `GET /v1/me/invitations` · `POST /v1/invitations/{id}/accept` | The caller's invitations, to their own verified phone, in any organization; accept one, which activates the membership. **Built 19 Dec 2026** | Any signed-in user, no organization selected; accept is keyed to the user · `invitation_not_found` (404; also someone else's), `invitation_not_pending`, `invitation_expired`, `already_member` (409), `organization_inactive` (403). Publishes `membership.activated` |
| `GET /v1/members` · `POST /v1/members/{id}/role` `{role_code}` · `POST /v1/members/{id}/suspend` · `/reinstate` · `/remove` | The live members (with the name they gave, null when none, from 30 Dec 2026, and the phone they were invited on); change a role; suspend, reinstate or remove. **Built 19 Dec 2026** | As for invitations, by the member's current and new role; never one's own membership; sensitive · key · `member_not_found` (404), `own_membership`, `not_permitted`, `step_up_required` (403), `role_unchanged`, `role_change_pending`, `member_not_active`, `member_not_suspended` (409). A change to or from Owner or Finance needs the caller's step-up; with two or more active Owners it answers 202 `pending_approval` (TEAM-05). Publishes `membership.role_changed` and `membership.status_changed`; the last active Owner is kept by the commit-time check. shared ends the member's cashier sessions when the change takes tills away (worker consumer; POS requests are refused at once regardless) |
| `GET /v1/role-change-requests` · `POST /v1/role-change-requests/{id}/withdraw` | TEAM-05's pending role-change requests, each open for seven days, until `expires_at` (2 Jan 2027; migration `20270104000013`, approved by Mwapsam 2 Jan 2027); the requester withdraws one, which supersedes its approval. **Built 20 Dec 2026** (migrations `20261219000009`–`0010`, self-review approved by Mwapsam 20 Dec 2026) | `team.manage` (Owner); withdraw is the requester's only, sensitive · key · `request_not_found` (404, stored; also another organization's), `not_permitted` (403), `request_not_pending` (409, stored). Publishes `role_change.withdrawn` |
| `POST /v1/tills` `{code, name, branch_id?}` · `GET /v1/tills` · `GET /v1/tills/current` · `PATCH /v1/tills/{id}` `{branch_id}` | Tills of the organization, each in a branch (the default branch when none is named; U6). **Built 18 Dec 2026; branches 24 Dec 2026.** Moving a till is refused while it has a till session open or being counted (`till_session_open`, 409, stored); `branch_not_found` and `till_not_found` are 404, stored; sales and till sessions keep the branch they were made in. `GET /v1/tills/current` (cashier token, built 31 Dec 2026) gives the terminal's own till and its organization's `product` (`null` when none is stored), with or without an open till session (POS-26) | Owner, Manager (writes, `till.manage`); every active member reads · key (writes) · `till_code_taken` (409, stored). Proposed: code 1–8 letters or digits, upper-cased (`till_code_invalid`); name 1–80 characters (`till_name_required`, `till_name_too_long`); the list returns at most 500, unpaged |
| `POST /v1/branches` `{code, name}` · `GET /v1/branches` · `GET`/`PATCH /v1/branches/{id}` `{name?, phone?, address?}` (phone and address built 2 Jan 2027, slice 2d) | The organization's branches, the default first (U6, decided 23 Dec 2026). **Built 24 Dec 2026** | Owner (writes, `branch.manage`); every active member reads · key (writes) · `branch_code_taken` (409, stored, the default's `B01` included), `branch_not_found` (404, stored). Proposed: code 1–8 letters or digits, upper-cased (`branch_code_invalid`); name 1–80 characters (`branch_name_required`, `branch_name_too_long`, `name_has_control_character`); the list returns at most 500, unpaged. The default branch may be renamed, never closed; nothing deletes a branch |
| `POST /v1/devices/{id}/challenges` · `POST /v1/cashier-sessions` · `DELETE /v1/cashier-sessions/current` | A challenge for the terminal to sign, start a cashier session with it, sign out (shared). **Built 18 Dec 2026** | Challenge: any signed-in user, no key, stateless. Start: `till.operate`, the member's own token bound to the organization, key, sensitive; answers a `cashier_token` (a retry returns the same one). Sign out: the cashier token, key · `challenge_invalid`, `challenge_expired` (400), `challenge_used`, `till_session_open` (409), `device_not_bound`, `device_revoked` (403), `session_not_active` (401) |
| `GET /v1/cashier-sessions` · `POST /v1/cashier-sessions/{id}/revoke` | The organization's active cashier sessions; end one, for example for a lost terminal (shared; decided by Mwapsam 19 Dec 2026). **Built 19 Dec 2026** (migration `20261219000000`, self-review approved by Mwapsam 19 Dec 2026) | Owner, Manager (`till.manage`), the member's own token; revoke is sensitive · key · `cashier_session_not_found` (404, stored; also another organization's), `cashier_session_ended` (409, stored). The device stays enrolled. Proposed: the list at most 500 |
| `POST /v1/tills/{id}/sessions` · `POST /v1/till-sessions/{id}/close` · `GET /v1/till-sessions/current` | Open, count and close a till session; the device's live session. **Built 18 Dec 2026** (POS requests: the cashier token) | Owner, Manager, Cashier (`till.operate`); closing also needs to be the opener or hold `till.manage` · key · `till_not_found`, `till_session_not_found` (404), `session_already_open`, `session_closed`, `variance_needs_approval` (409: the count is recorded, the session held in `counting` and `till_session.variance_held` published for approval, DEC-37's safe default; the worker closes the session when the latest count's variance is approved, 19 Dec 2026), `amount_negative`, `unsupported_currency`, `currency_mismatch` (400); `open_sales_remain` (409, stored; built with sales 18 Dec 2026); `held_sales_remain` (409, stored: the opener's own offline sales wait for review; 2 Jan 2027) |
| `GET /v1/till-sessions/disconnected`; `POST /v1/till-sessions/{id}/close` and the four void and cancel endpoints with `approver` `{user_id, pin}`, or a member's own token after a step-up | Clear and close the session of a till whose device was revoked (slice 2c). **Built 2 Jan 2027** (migrations `20270104000004`–`0006`, approved by Mwapsam 2 Jan 2027) | Owner, Manager (`till.manage`; a sale's void `sale.void`) · key · `till_still_connected` (409, stored), `step_up_required` (403, stored), the PIN refusals, and each endpoint's own |
| `GET`, `PUT /v1/restaurant/guest-settings`; `GET`, `POST /v1/restaurant/guest-codes` | What a branch's guests can do and at which till; the codes on its tables and for its menu (V32, M3). **Built 2 Jan 2027** (migration `20270104000007`, approved by Mwapsam 2 Jan 2027) | Owner, Manager (`table.manage`) · key · `guest_till_required` (400); `branch_not_found`, `till_not_found`, `table_not_found` (404), `till_inactive`, `version_conflict`, `table_closed` (409), all stored |
| `GET /v1/restaurant/guest-orders`; `POST /v1/restaurant/guest-orders/{id}/confirm`, `/refuse`; `POST /v1/restaurant/sittings/{id}/close`, `/refuse-orders` | Staff answer a phone's first order, refuse every one waiting at a table at once, and end a sitting no one confirmed (V32, M3). **Built 2 Jan 2027** | `sale.create` at any till of the branch; refusing also `till.manage` with a member's own token, or at another till with a PIN when the order's till is disconnected · key · `guest_order_not_found`, `sitting_not_found` (404), `guest_order_decided`, `guest_order_changed`, `sitting_closed`, `sitting_has_order`, `session_closed` (409), and a dish's own, all stored |
| `GET /v1/guest/menu`; `POST /v1/guest/orders`, `/{id}/withdraw`; `GET /v1/guest/sitting`; `POST /v1/guest/bill-shares` | A restaurant's guest, with no sign-in (V32, M3): the menu, an order, taking back one still waiting, what they sent and owe, holding a share. No payment. From a browser, only a page served at `GUEST_WEB_ORIGIN` may call these (CORS; none when unset). **Built 2 Jan 2027** | The `Guest-Code` or `Guest-Token` header (§4) · the order's own id, or a key for a share or a take-back · `code_not_found`, `guest_order_not_found` (404), `guest_order_decided`, `guest_menu_off`, `ordering_closed`, `table_served_by_staff`, `other_table_code`, `order_waiting`, `too_many_orders_waiting`, `order_has_bill`, `sitting_closed`, `phone_not_confirmed`, `share_already_held` (409), `phone_blocked` (403), `rate_limited` (429) |
| `GET /v1/organizations/{id}/owners`; `POST /v1/organizations/{id}/owner-actions`; `GET /v1/owner-actions`; `POST /v1/owner-actions/{id}/approve`, `/reject`, `/withdraw` | ScanPay staff suspend or remove one of exactly two active Owners, or move a sole Owner to a new number (slice S). **Built 2 Jan 2027** (migration `20270104000008`, approved by Mwapsam 2 Jan 2027) | Staff holding `manage_owners`; approving and rejecting need a second one · key · `not_permitted`, `own_account`, `own_business` (asking, approving or rejecting for a business one belongs to), `self_approval` (403); `organization_not_found`, `owner_not_found`, `owner_action_not_found` (404); `not_two_owners`, `not_sole_owner`, `phone_in_use`, `number_already_changed`, `owner_action_open`, `owner_action_not_pending` (409) |
| `POST /v1/business-lookups` `{tpin}` or `{owner_phone}` | ScanPay staff find the business of an Owner they act on (slice S; decided by Mwapsam 2 Jan 2027). Exact matches only; answers each business's id, names and active Owners by name, at most 20, and no phone number. **Built 2 Jan 2027** (migrations `20270104000009` and `20270104000010`, **approved by Mwapsam 2 Jan 2027**) | Staff holding `manage_owners` · key · audited with the businesses found, never the number or TPIN; the command keeps only their ids · `invalid_request`, `invalid_tpin`, `invalid_phone` (400); `not_permitted` (403). Finding none is 200 with an empty list |
| `POST /v1/products/import` (`text/csv`) | Add every product of a file, or none (slice 2e). **Built 2 Jan 2027** | Owner, Manager (`catalogue.manage`), a member's or cashier token · key · `import_rows_invalid` with `rows`, `import_unreadable`, `import_header_invalid`, `import_empty`, `import_too_many_rows` (400), `import_too_large` (413) |
| `GET /v1/reports/rejected-sales` | The rejected offline sales of a period, named one by one (slice 2f). **Built 2 Jan 2027** | As the other reports |
| `GET /v1/reports/self-reviewed-sales` | The held offline sales that the member who uploaded them also decided, which only a business's only active member may do (APR-05). **Built 2 Jan 2027** | As the other reports |
| `GET /v1/products?cursor=…&limit=…&active=…&barcode=…&q=…&changed_since=…` · `POST /v1/products` · `PATCH /v1/products/{id}` | Minimum product catalogue (retail's: V4a, decided 18 Dec 2026): create, page through, and change name, price, SKU, barcode or active flag; never deleted. `barcode` finds the product with exactly that barcode (POS-13); `q` finds any part of a name or SKU, or the start of a barcode; `changed_since`, an `as_of` the list returned, gives only products new or changed since, stopped ones included and stock movements not (built 31 Dec 2026); and every product carries its `stock_on_hand`, `null` when stock isn't tracked. **Built 18 Dec 2026** (migration approved by Mwapsam 18 Dec 2026, merges once CI passes on the pull request) | Owner, Manager (writes, `catalogue.manage`); every role reads (`catalogue.read`); reads and writes take a member's token or a till terminal's cashier token: a Manager or Owner signed in at a till with their PIN may also create and change products with the till's cashier token, a Cashier is refused, and the audit record names the member, the cashier session and the device (decided 27 Dec 2026, slice 2e; built 31 Dec 2026, no migration) · key (writes); an update carries the product's `version` · `sku_taken`, `barcode_taken`, `version_conflict` (409, stored), `product_not_found` (404, stored). Decided by Mwapsam 18 Dec 2026: price 1–100,000,000 ngwee (`price_invalid`); SKU and barcode unique per organization, inactive products included. Proposed: `product_name_required`, `product_name_too_long`, `sku_invalid` (1–64 letters, digits, `.`, `_`, `-`, upper-cased), `barcode_invalid` (1–64 letters or digits), `nothing_to_change`, `version_invalid`; 100 a page by default, at most 500 |
| `POST /v1/sales` | Create an open sale with its lines, keyed by the device's sale id; returns the server's payable amount, no receipt number (CR-V20). **Built 18 Dec 2026** (POS requests: the cashier token; migration `20261218000009`, self-review approved by Mwapsam 18 Dec 2026) | Owner, Manager, Cashier (`sale.create`), only the till session's opener · sale id · `empty_sale`, `too_many_lines`, `quantity_invalid` (400, not stored), `sale_id_invalid`, `amount_out_of_range`, `currency_mismatch` (400), `product_not_found` (404), `product_inactive`, `session_closed` (409), `not_permitted` (403), `device_not_bound`, `idempotency_conflict`. `price_invalid` can't occur: lines carry no price (decided 18 Dec 2026). Proposed: 1–200 lines, quantity 1–9,999, payable at most K10,000,000; the sale id a UUID v7 at most 10 minutes old and 2 ahead (decided 18 Dec 2026) |
| `POST /v1/sales/{id}/tenders` | One tender of an open sale: cash, or (V25) a payment the cashier records as made outside Scanpay, for `amount_minor` or everything left. The tender that brings the sale's tenders to the payable amount stored at creation completes it and issues its receipt number (`B01-<till code>-<sequence>`; decided 18 Dec 2026); an earlier one leaves it open. Locks the sale first (CR-V20). Cash has change, worked out on the cash part alone; a recorded tender is labelled `recorded_by_cashier`, never verified, never till cash. At most 10 a sale. With `POS_RECORDED_TENDERS` off (the default) only one cash tender for the whole amount is accepted. **Built 18 Dec 2026; split and recorded tenders built 23 Dec 2026 (Proposed shape)** | Owner, Manager, Cashier (`sale.create`), only the till session's opener · key · `underpaid`, `amount_exceeds_remaining`, `tender_kind_disabled` (422), `total_mismatch`, `change_mismatch`, `sale_not_open`, `too_many_tenders` (409), `sale_not_found` (404), `not_permitted` (403), `amount_negative`, `unsupported_currency`, `currency_mismatch`, `tender_amount_invalid`, `method_invalid`, `reference_invalid` (400), `idempotency_conflict`. Audited as `tender_sale`, or `record_external_tender` for a recorded tender |
| `POST /v1/sales/{id}/void` | Void an open sale (before any tender), with a reason. Locks the sale first, so a racing tender and void have one winner (CR-V20). **Built 18 Dec 2026**, at a terminal of the sale's till only (decided 18 Dec 2026) | Owner, Manager (`sale.void`, also in an R-10 takeover); a Cashier only their own sales in the till session they hold (`sale.void_own`) · key · `sale_has_tender`, `sale_not_open` (409), `sale_not_found` (404), `not_permitted` (403), `reason_required`, `reason_too_long`, `reason_invalid` (400, not stored; Proposed: 1–200 characters), `idempotency_conflict`. Audited |
| `GET /v1/sales/{id}` · `GET /v1/sales?cursor=…&limit=…&till_session_id=…&state=…&mine=…` | Sale, allocations and receipt; the list is summaries (no lines), newest first, 50 a page by default and at most 200 (Proposed). Each says `refunded_minor`, the cash paid back on it so far (30 Dec 2026). `mine=true` keeps only the sales the caller made, with any other filter (slice 2c, 1 Jan 2027). **Built 18 Dec 2026** (the list with migration `20261218000010`, self-review approved by Mwapsam 18 Dec 2026) | Owner, Manager, Finance, Viewer (`sale.read`, a member's token or a terminal); a Cashier, at the terminal, the sales they made on any drawer and every sale of till sessions they opened (`sale.read_own`; slice 2c, decided 27 Dec 2026, built 1 Jan 2027); organization from session · `sale_not_found` (404) |
| `GET /v1/receipts/{number}` · `POST /v1/receipts/{number}/reprints` (a Restaurant bill's at `/v1/restaurant/receipts/{number}`, same rules; 27 Dec 2026) | Receipt data (number, issue time, organization name, till, lines, cash tender, reprint count, and since 30 Dec 2026 `refunded_minor` and each line's `returned_quantity`); record a reprint, numbered per receipt (POS-09). **Built 18 Dec 2026** (migration `20261218000010`, self-review approved by Mwapsam 18 Dec 2026) | Read: as a sale is (`sale.read`, a member's token or a terminal; `sale.read_own` at the terminal for the sales one made and one's own till sessions); corrected 18 Dec 2026, this row listed `receipt.reprint`'s holders. Reprint: `receipt.reprint` (Owner, Manager, Cashier) at a till terminal, with `sale.read`, or `sale.read_own` for one's own till sessions only (Mwapsam, 1 Jan 2027: not widened to one's own sales in a colleague's session); key · `receipt_not_found` (404), `not_permitted` (403), `idempotency_conflict` (409) |
| `GET /v1/approvals` · `POST /v1/approvals/{id}/approve` · `POST /v1/approvals/{id}/reject` `{reason}` | Pending approval requests (workflow: cash-up variances, Phase 1, and cash refunds, Phase 2; decided by Mwapsam 19 Dec 2026); approve or reject one with a reason. An approval moves no money (R4). **Built 19 Dec 2026** (migrations `20261219000003`–`0004`, self-review approved by Mwapsam 19 Dec 2026) | Owner, Manager (`cash.approve`); sensitive · key · `approval_not_found` (404, stored), `approval_not_pending` (409, stored), `self_approval` (403, stored: never the requester, R7; for a variance only, a single-member organization's member may decide their own count), `reason_required`, `reason_too_long`, `reason_invalid` (400, not stored; 1–500 characters), `idempotency_conflict`. Publishes `approval.decided`; retail closes the session only if the approved count is still its latest (stored `approval_stale` otherwise). A `member_role_change` request (TEAM-05, built 20 Dec 2026) has no amount, is listed and decided only with `team.approve` (Owner), never by its requester or the member it changes (`self_approval`), and approving it needs the approver's step-up (`step_up_required`, 403, stored); seven days after it was made it is neither listed nor decided (`approval_expired`, 409, stored; 2 Jan 2027); organization then rechecks and applies it. At a till, `POST /v1/approvals/{id}/view` (1 Jan 2027; cashier token and the manager's PIN; no key, it changes nothing) shows a pending variance or refund with its amount before the decision |
| `GET /v1/approvals/self-approved` | The cash refunds, ticket refunds, bill refunds and till differences a business's only active member approved alone (APR-05), newest first, in pages. **Built 2 Jan 2027**, no migration: who asked and who approved are one person | `cash.approve`, a member's own token (who may read it is Proposed) |
| `POST /v1/returns` `{sale_id, lines[{line_no, quantity, restock?}], reason}` · `GET /v1/returns/{id}` | Phase 2, POS-14: record a return of a completed sale's lines, authorized as it is recorded; priced by the server from the sale. Never creates a refund. No return window (refund policy Open). **Built 19 Dec 2026** (migrations `20261219000005`–`0006`, self-reviews approved by Mwapsam 19 Dec 2026) | Owner, Manager (`return.authorize`), a member's token; sensitive · key · `sale_not_found`, `line_not_found` (404, stored), `sale_not_completed`, `exceeds_returnable` (409, stored), `empty_return`, `too_many_lines`, `quantity_invalid`, `duplicate_line`, `reason_required`, `reason_too_long`, `reason_invalid` (400, not stored), `idempotency_conflict`. Read: `sale.read`, or a terminal with `refund.request` |
| `POST /v1/cash-refunds` `{return_id, currency, amount_minor}` · `GET /v1/cash-refunds/{id}` · `POST /v1/cash-refunds/{id}/execute` | Phase 2, POS-15: request a cash refund against one return; workflow opens a `cash_refund` approval, decided through `/v1/approvals` (decided by Mwapsam 19 Dec 2026, replacing a separate `/authorize` endpoint); the opener of the till's open session pays it out, recording a `refund_out` cash movement that cash-up subtracts. Publishes `cash_refund.requested` and `cash_refund.executed`. **Built 19 Dec 2026** (with `20261219000007`) | Request: Owner, Manager, Cashier (`refund.request`), the cashier token; payout: `till.operate`, the session's opener only; sensitive · key · `return_not_found`, `refund_not_found` (404, stored), `exceeds_refundable`, `refund_not_authorized`, `session_closed`, `insufficient_cash` (409, stored: never more than the session's expected cash; payouts lock the session so concurrent ones take turns), `currency_mismatch` (400, stored), `amount_invalid`, `amount_negative`, `unsupported_currency` (400, not stored), `not_permitted` (403), `idempotency_conflict` |
| `GET /v1/restaurant/receipts/{number}/refundable` · `POST /v1/restaurant/bills/{id}/refunds` `{lines[{line_no, quantity}], reason}` · `GET /v1/restaurant/bill-refunds/{id}` · `POST /v1/restaurant/bill-refunds/{id}/execute` | V5, POS-14, POS-15: refund dishes of a paid Restaurant bill. The server prices them from the bill and caps the cash at what the bill kept, refusing `other_refund_pending` while an undecided refund holds cash it needs; the `GET` finds the dishes by the customer's receipt at any till, and shows nothing else of a colleague's bill; workflow opens a `bill_refund` approval, decided through `/v1/approvals`, also with a manager's PIN at the till. The bill shows its `refunds` and `refundable_lines`. **Built 2 Jan 2027** (migrations `20270104000014`–`0015`, approved by Mwapsam 2 Jan 2027) | `refund.request` at a till to ask; `till.operate` and the session's opener to pay out, both sensitive; read with `sale.read`, or `refund.request` at a till |
| `GET /v1/reports/sales?from=…&to=…` · `GET /v1/reports/products?from=…&to=…&cursor=…&limit=…` · `GET /v1/reports/cashiers?…` | Phase 2, POS-17: totals per day, per product and per member from retail's daily totals, never the live tables; whole Africa/Lusaka days, both ends included, at most 366 (Proposed); 50 rows a page by default, at most 200. The worker fills the totals, so they trail the till. By branch waits for U6. **Built 21 Dec 2026** (migration `20261221000000`, self-review approved by Mwapsam 21 Dec 2026) | Owner, Manager, Finance, Viewer (`sale.read`), a member's token · `invalid_request` (400), `not_permitted` (403) |
| `GET /v1/exports/sales?from=…&to=…` · `/returns` · `/cash-refunds` · `/till-sessions` · `/restaurant-bills` (Restaurant only, 27 Dec 2026; same period) · `/restaurant-bill-refunds` (Restaurant only, 2 Jan 2027; one row a refunded dish, on the day paid out) · `/transit-tickets` (Transit only, 27 Dec 2026; same period; one row a ticket of a paid sale) · `GET /v1/exports/products` | Phase 2, POS-18: the organization's own records as CSV, streamed 1,000 rows at a time (Proposed) and never stored (D-13); whole Africa/Lusaka days, at most 366. Money in ngwee, staff by id only; text a spreadsheet would run as a formula gets a leading `'`. A failure after the first page breaks the download, never ends it quietly. **Built 21 Dec 2026** (migrations `20261221000001`–`0002`, self-reviews approved by Mwapsam 21 Dec 2026) | Owner, Manager, Finance (`data.export`), a member's token; sensitive: the export is audited before its first row, a refusal too. No idempotency key: each request is a new export · `invalid_request` (400), `not_permitted` (403) |
| `POST /v1/products/{id}/stock/tracking` `{count}` · `DELETE /v1/products/{id}/stock/tracking` · `POST /v1/products/{id}/stock/movements` `{kind, quantity, reason?}` · `GET /v1/products/{id}/stock/movements?before=…&limit=…` | Phase 2, POS-13 (V4b decided 19 Dec 2026; decided by Mwapsam 21 Dec 2026): track a product's stock from an opening count, stop tracking, record goods received or an adjustment with its reason, and read a product's movements, newest first. Sales and returns move stock by themselves, in the transaction that completes the sale or records the return; a return puts back only the lines marked `restock`, and only if the product is tracked when the return is recorded, whenever the sale ran; the stored `restock` says what happened. The level is the product's `stock_on_hand` (see the catalogue row). Whole units only (V3 Open); the level may go below zero. **Built 21–23 Dec 2026** (migrations `20261221000003`–`0004`; self-reviews approved by Mwapsam 23 Dec 2026) | Owner, Manager (`stock.manage`); the opening count also takes a till terminal's cashier token (slice 2e, built 31 Dec 2026; a Cashier is refused), the rest a member's token only; the history needs `sale.read` (a Cashier has none). Sensitive: audited, with the reason, a refusal too · key (writes) · `stock_already_tracked`, `stock_not_tracked`, `product_not_found` (404; also a malformed id), `idempotency_conflict` (409, stored); `quantity_invalid`, `reason_required`, `reason_too_long`, `reason_invalid` (400, not stored); `not_permitted` (403). Proposed: at most 1,000,000 units a movement; 50 a page by default, at most 200 |
| `GET /v1/stock?branch_id=…&changed_since=…&cursor=…&limit=…` (1 Jan 2027) | Stock levels by product and branch, and what changed since; each branch has its own. The four stock calls above take a `branch_id` too | Every role (`catalogue.read`); a member's token or a till's cashier token (its own branch only) · `branch_not_found`, `branch_required` (a member of a business with several active branches must name one; not on this read), `changed_since_invalid`, `full_read_needed` (an `as_of` read for another branch) |
| Phase 3: `POST /v1/sync/sales` | Offline cash sales (V17) | Cashier · sale id per item · `too_old` (review queue), `device_revoked`, per-item results. Optional `till_session_id`, the session it was made in; held as `made_by_unverified` when it doesn't check out (2 Jan 2027; also `POST /v1/transit/sync/ticket-sales`) |
| `POST /v1/restaurant/orders/{id}/cancel` with a member token (27 Dec 2026) | V5: an Owner or Manager cancels any branch's open order from the workspace, with a reason; a cancel of an order the kitchen has records a `cancel` ticket | `till.manage` · Idempotency-Key · `not_permitted`, `order_not_found`, `order_not_open`, `reason_*`, `product_not_enabled` |
| `GET /v1/restaurant/orders?cursor=…&limit=…` (27 Dec 2026) | V5: the open orders of the till's branch, oldest first, as summaries; each order still read and changed only at its own till | Cashier token of any till · 1 to 100 a page · `product_not_enabled` outside Restaurant |
| `GET /v1/restaurant/menu?branch_id=…` · `POST /v1/restaurant/menu/groups` `{name}` · `PATCH …/groups/{id}` `{version, name?, position?}` · `POST …/groups/{id}/retire` `{version}` · `PUT /v1/restaurant/menu/dishes/{product_id}` `{version, group_id, station, position?, choice_ids}` · `POST …/dishes/{product_id}/off-today` and `/back-on` `{branch_id?}` (31 Dec 2026) | V33: the menu in one read; its groups; what it says of a dish; a dish off for today in one branch (a till's own, or for a member the one named, else the default) | Read `catalogue.read`; change `catalogue.manage`; a member's token or a till's cashier token · Idempotency-Key · `menu_group_name_taken`, `menu_group_not_found`, `menu_group_retired`, `product_not_found`, `choice_not_found`, `too_many_choices`, `choice_repeated`, `position_invalid`, `nothing_to_change`, `dish_already_off`, `dish_not_off`, `branch_not_found`, `version_conflict`, `product_not_enabled` |
| `POST /v1/restaurant/choices` `{name, options}` · `POST …/{id}/retire` `{version}` · `POST …/{id}/options` `{name, price_change_minor}` · `POST …/{id}/options/{option_id}/retire` `{version}` (31 Dec 2026) | V33: the questions a waiter must ask and their 1 to 20 options; names and prices never edited, only retired and added | `catalogue.manage`, as above · Idempotency-Key · `choice_name_taken`, `option_name_taken`, `options_required`, `too_many_options`, `last_option`, `choice_retired`, `option_retired`, `option_not_found`, `version_conflict` |
| `POST /v1/restaurant/orders/{id}/lines` `{…, option_ids?}` · `PATCH …/lines/{line_no}` `{option_ids}` (31 Dec 2026) | V33: a line answers its dish's questions, and its answers change by a new record | Cashier token of the order's till · Idempotency-Key · `choice_required`, `option_not_found`, `answer_repeated`, `too_many_answers`, `dish_off_today` (adding only) |
| `GET /v1/restaurant/bills?cursor=…&limit=…` (31 Dec 2026) | V5: the billed, unpaid orders of the till's branch, oldest first, each with every part of its bill and what is left on it; each bill still read, paid and voided only at its own till | Cashier token of any till · 1 to 100 a page · `product_not_enabled` outside Restaurant |
| `POST /v1/restaurant/bills/{id}/shares` `{kind: items, items: [{line_no, unit_no, shared_by?}]}`, `{kind: equal, people}`, `{kind: equal, join_share_id}` or `{kind: all}` · `POST …/shares/{share_id}/release` · `POST …/shares/{share_id}/tenders` (a tender's body) (1 Jan 2027) | V32, M2: one bill, several payments. The server works out each share; each payment has its own receipt number and tax part; the last one pays the bill | Cashier token at the bill's till, `sale.create`; only the till session's opener records payments; `POS_RECORDED_TENDERS` on · Idempotency-Key · `share_people_invalid`, `share_items_invalid`, `bill_not_found`, `share_not_found`, `item_not_found`, `bill_not_open`, `session_closed`, `bill_has_tender`, `bill_already_split`, `nothing_to_share`, `item_taken`, `split_by_items_closed`, `split_changed`, `split_too_small`, `too_many_shares`, `share_not_held`, `amount_exceeds_remaining`, `total_mismatch`, `split_tender_not_allowed`, `tender_kind_disabled`, `product_not_enabled`. A bill's own void and tenders add `bill_has_shares` |
| `POST`/`GET /v1/transit/routes` · `PATCH /v1/transit/routes/{id}` · `POST /v1/transit/routes/{id}/retire` (27 Dec 2026) | V2: Transit routes, organization-wide, 2 to 50 stops fixed at creation; create, rename and retire with `transit.manage` (Owner, Manager), list by any member or a till's cashier token (a member token for writes). **Built 27 Dec 2026** | `product_not_enabled`, `not_permitted`, `route_name_taken`, `stops_duplicate`, `stops_count_invalid`, `route_not_found`, `route_retired`, `version_conflict`, `idempotency_conflict` |
| `POST`/`GET /v1/transit/routes/{id}/fares` · `POST /v1/transit/fares/{id}/cancel` · `POST`/`GET /v1/transit/trips` · `GET /v1/transit/trips/{id}` · `POST /v1/transit/trips/{id}/depart` · `POST /v1/transit/trips/{id}/cancel` (27 Dec 2026) | V2: fares per forward stop pair, start-dated (`transit.manage`); trips with 1 to 200 seats, scheduled and cancelled with `transit.manage`, departed with `till.manage` at a till or not; any member or till reads. **Built 27 Dec 2026** | `product_not_enabled`, `not_permitted`, `route_not_found`, `route_retired`, `stop_not_on_route`, `effective_from_in_past`, `fare_not_found`, `fare_cancelled`, `fare_already_started`, `departs_at_in_past`, `trip_exists`, `trip_not_found`, `trip_departed`, `trip_cancelled`, `trip_has_tickets`, `version_conflict`, `idempotency_conflict` |
| `POST /v1/transit/ticket-sales` · `GET /v1/transit/ticket-sales/{id}` · `POST /v1/transit/ticket-sales/{id}/tenders` · `POST /v1/transit/ticket-sales/{id}/void` · `GET /v1/transit/tickets/{id}` · `POST /v1/transit/tickets/{id}/validate` (27 Dec 2026) | V2: an open ticket sale for one trip (the device's sale id its key; 1 to 20 tickets priced from the fares in force; seats held at once), tendered by the till session's opener by a sale's rules, voided before any tender by its creator or `till.manage`; a ticket validated once at any till while its trip is scheduled; read by `sale.read` or any till (cashier token for the till routes). **Built 27 Dec 2026** | `product_not_enabled`, `not_permitted`, `ticket_sale_id_invalid`, `ticket_count_invalid`, `stops_not_forward`, `stop_not_on_route`, `trip_not_found`, `trip_departed`, `trip_cancelled`, `fare_not_set`, `trip_full`, `session_closed`, `ticket_sale_not_found`, `ticket_sale_not_open`, `ticket_sale_has_tender`, `void_not_allowed`, a sale tender's codes, `ticket_not_found`, `ticket_already_validated`, `ticket_not_valid`, `ticket_expired`, `ticket_refund_pending`, `idempotency_conflict` |
| `POST /v1/transit/tickets/{id}/refunds` · `GET /v1/transit/ticket-refunds/{id}` · `POST /v1/transit/ticket-refunds/{id}/execute` (27 Dec 2026) | V2: cancelling a paid ticket is an approved refund. Asked for at any till (`refund.request`, sensitive) for a valid ticket while its trip is scheduled: the fare, never past the cash its sale kept less its other refunds (V25); decided through `/v1/approvals` (kind `ticket_refund`, `cash.approve`, never the requester except an organization's only active member; R4, R7); paid out by the opener of an open till session (`till.operate`, sensitive) with a `refund_out` movement, cancelling the ticket in the same transaction. Read by `sale.read` or `refund.request` at a till. **Built 27 Dec 2026** | `product_not_enabled`, `not_permitted`, `ticket_not_found`, `ticket_refund_pending`, `ticket_already_validated`, `ticket_not_valid`, `ticket_expired`, `exceeds_cash_paid`, `refund_not_found`, `refund_not_authorized`, `session_closed`, `trip_departed`, `trip_cancelled`, `insufficient_cash`, `idempotency_conflict` |
| `GET /v1/transit/receipts/{number}` · `POST /v1/transit/receipts/{number}/reprints` · `POST /v1/transit/sync/ticket-sales` · `GET /v1/transit/sync/held` · `POST /v1/transit/sync/held/{id}/accept` · `POST /v1/transit/sync/held/{id}/reject` (27 Dec 2026) | V2 receipts by a sale receipt's rules; V17 for Transit: a cash ticket sale made offline, keyed by its sale id, paid on arrival (201) or held (202) for `sync.review` (Owner, Manager; never the member who synced it unless the only active member); accept and reject take an `Idempotency-Key`, sensitive and audited. Transit only | `product_not_enabled`, `not_permitted`, `receipt_not_found`, `sale_id_invalid`, `made_at_invalid` (not stored), `provisional_reference_invalid`, `provisional_reference_taken`, `trip_not_found`, `stop_not_on_route`, the seat codes, `amount_out_of_range`, `total_mismatch`, `change_mismatch`, `underpaid`, `held_sale_not_found`, `held_sale_not_open`, `self_review`, `sale_exists`, `session_closed`, `idempotency_conflict`. Accepting, Retail and Transit alike (1 Jan 2027): optional `{made_by_user_id}`; `maker_unclear`, `not_a_possible_maker`, `session_not_makers`, `till_in_another_branch` |
| Phase 4 (Proposed; not designed): `/v1/restaurant/…`, then `/v1/fuel/…`, then `/v1/transit/…` (Transit before Fuel by owner override, 27 Dec 2026) | One namespace per product, so no endpoint serves two lifecycles. Retail keeps the endpoints above, unchanged | Each: `product_not_enabled` plus its own refusal codes. Fuel examples: `price_changed`, `outstanding_transactions`, `tender_kind_disabled` (V25) |

**Device and sale-id trust.**
- A device-generated UUID v7 is an identifier only.
- On every submission the server checks the device credential, its binding to the organization and till, the open session for the authenticated cashier, and the permission.
- The id's timestamp must fall inside an accepted window.
- Receipt numbers are issued only by the server (04 §8.4).

**Retail–payments boundary.** The rules are in 04 §8.4:
- Cash never leaves retail.
- Payment requests are outbox events with their own keys.
- Duplicate or late answers are harmless.
- Undelivered events leave the allocation "verification pending" and raise an alert.

### Deferred and Phase 5 endpoints (illustrative)

| Method and path | Purpose | Notes |
| --- | --- | --- |
| `POST /v1/auth/otp` · `POST /v1/auth/otp/verify` | Sign-in / new device; sign-up only for an invited or registered number (slice 1a) | Rate-limited per phone and IP |
| `POST /v1/sessions/refresh` · `DELETE /v1/sessions/{id}` | Session lifecycle | Refresh token rotation |
| `GET /v1/merchants/resolve?qr=…` | Resolve QR to verified merchant | Returns display identity only |
| `POST /v1/payments` | Create payment intent | Idempotent; returns intent with state |
| `GET /v1/payments/{id}` | Current state and timeline | Source of truth for the app |
| `GET /v1/payments?cursor=…` | History | Payer or business scope by token |
| `POST /v1/payments/{id}/disputes` | Report a problem | Opens ops case |
| `POST /v1/providers/{provider}/callbacks` | Provider callback receiver | Authenticated per §3; always 200 after durable store |
| `POST /v1/businesses` · `/kyc/...` | Merchant onboarding and KYC | Uploads via pre-signed URLs |
| `GET /v1/businesses/{id}/payments/stream` | Counter-mode live feed | SSE or WebSocket; only `succeeded` |
| POST /v1/businesses/{id}/conversations/{cid}/payment-requests | Request payment from a conversation (PAY-20, PAY-21) | Idempotent; checks permission, eligibility, restrictions, limits; optional invoice\_id |
| GET /v1/businesses/{id}/conversations · /messages | Conversations and record cards | Card state read from payments, never from the message |
| POST /v1/businesses/{id}/invitations · POST /v1/invitations/accept | Team invitations (TEAM-03) | Accept requires the caller's verified phone to match |
| GET /v1/approvals · POST /v1/approvals/{id}/decisions | Approver inbox and decisions (APR) | Step-up evidence attached where the policy requires it |
| Ops: /ops/v1/organizations/{id}/eligibility · /restrictions · /limits | Staff proposals (ELG) | Create an approval request; the change is written only after a second staff member approves |

### Authorization

- Every handler resolves an `Actor` (user, business membership and role, or staff grant) and checks the permission catalogue (Baseline 2.0 §11) per action, reading the member's current role on each request. Actions that need approval create a workflow request instead of executing (§7).
- Business-scoped queries always filter by `organization_id` from the authenticated membership, never from the request body (USR-05).
- **Permission codes** (Proposed, 18 Dec 2026; one per row of DEC-31's matrix, which is decided). Stored as reference data in `organization.permissions` and `organization.role_permissions` (migration `20261218000000`), and read through `organization.member_permissions_v1`. A conditional row of the matrix is two codes, so the view stays one row per permission:

| Code | Owner | Manager | Finance | Cashier | Viewer | DEC-31 row |
| --- | --- | --- | --- | --- | --- | --- |
| `team.manage` | ✓ | | | | | Invite or change any member. With two or more active Owners, changing another Owner's role or any change to or from Finance needs an independent Owner's approval and step-up by both; a sole Owner promotes or invites as Owner or Finance alone, with step-up (01 TEAM-05, decided 19 Dec 2026) |
| `team.manage_staff` | ✓ | ✓ | | | | Invite or change Cashier and Viewer members |
| `device.manage` | ✓ | ✓ | | | | Register or revoke a device; issue an enrollment code |
| `till.manage` | ✓ | ✓ | | | | Create or edit tills |
| `catalogue.manage` | ✓ | ✓ | | | | Create or edit products and prices |
| `till.operate` | ✓ | ✓ | | ✓ | | Start a cashier session; open or close a till session |
| `sale.create` | ✓ | ✓ | | ✓ | | Submit a sale |
| `sale.void` | ✓ | ✓ | | | | Void any open sale (V20) |
| `sale.void_own` | | | | ✓ | | Void one's own open sales (V20) |
| `receipt.reprint` | ✓ | ✓ | | ✓ | | Record a reprint |
| `sale.read` | ✓ | ✓ | ✓ | | ✓ | Read sales and receipts |
| `sale.read_own` | | | | ✓ | | Read the sales one made, and those of one's own till session |
| `catalogue.read` | ✓ | ✓ | ✓ | ✓ | ✓ | Read products |
| `cash.approve` | ✓ | ✓ | | | | Approve a cash-up variance (Phase 1, 19 Dec 2026) or a cash refund (Phase 2), never one's own (R7) |
| `team.approve` | ✓ | | | | | Decide another Owner's role-change request (TEAM-05; 20 Dec 2026), never one's own or one about oneself |
| `return.authorize` | ✓ | ✓ | | | | Record a return of a completed sale (Phase 2, POS-14; 19 Dec 2026) |
| `refund.request` | ✓ | ✓ | | ✓ | | Request a cash refund against a return, or of a Restaurant bill's dishes (Phase 2, POS-15; 19 Dec 2026) |
| `data.export` | ✓ | ✓ | ✓ | | | Export records in bulk (Phase 2, POS-18; 21 Dec 2026) |
| `stock.manage` | ✓ | ✓ | | | | Track a product's stock, receive stock and adjust it (Phase 2, POS-13; 21 Dec 2026) |
| `branch.manage` | ✓ | | | | | Create and rename branches (U6; 23–24 Dec 2026) |
- Ops endpoints live on a separate host, require SSO + MFA, and are audit-logged.

## 3. Payment provider integration (Phase 5; multi-provider; MTN first)

> **Phase 5.** Nothing in this section is built in Phases 1–4. Provider documents received so far are summarised in `docs/providers/`; none is a confirmation. Settlement design input: `docs/findings/2026-12-15-payment-settlement-design-notes.md`. Platform facts from the Ericsson Open API doc (PA9) to carry into the adapter once MTN Zambia confirms them: callbacks are sent once with no retry, so every pending item is polled; errors arrive as HTTP 500 with codes; a duplicate reference returns 409.

A callback is treated as a hint, not proof: Scanpay acts only on an outcome it has confirmed by querying MTN directly.

**Assumption to verify before G4:** the description below follows the general shape of MTN's MoMo Open API (collection request-to-pay with a client-supplied reference ID, a status query by that ID, an optional callback URL, and a separate disbursement product). The current version, Zambia-specific behaviour, callback authentication, rate limits and sandbox fidelity must be confirmed from MTN documentation and our commercial agreement.

Generic MoMo documentation is not assumed to match MTN Zambia's current contract or sandbox behaviour; Phase 0 confirms them in writing. The same confirmation is required for every later provider before its adapter is built.

### Provider adapter

- A `PaymentProvider` Rust trait: `request_collection`, `query_collection`, `request_disbursement`, `query_disbursement`, `parse_callback`. It is introduced in Phase 5, when MTN and the simulated provider give it two real implementations (KISS). Both pass the same contract test suite (Liskov), including scripted failures (06 §5).
- The client-generated provider reference (UUID) is stored on the intent **before** the outbound call, so a timeout can always be queried.
- Outbound calls have explicit connect and total timeouts; retries only on safe operations (queries), never by re-sending a collection request with a new reference.
- Provider credentials and API keys live in the secret store, are rotated on a schedule, and are never logged.

### Providers and integration model (GD-1)

| Adapter | Method | Gate | Notes |
| --- | --- | --- | --- |
| `mtn_momo` | Mobile money | G1 | First implementation |
| `airtel_money` | Mobile money | G1+ sub-gate | Contract, sandbox and statements to confirm |
| `zamtel_kwacha` | Mobile money | G1+ sub-gate | Contract, sandbox and statements to confirm |
| `card_{partner}` | Cards | G1+ sub-gate | Acquirer or processor not selected; prefer hosted fields or tokenization so card data never touches Scanpay servers; card-data compliance scope confirmed with the partner |

**Integration model (ADR-010, open):** direct integration with each provider, or one aggregator offering several methods. Instacom Payment Solutions was previously considered; it is not selected and its capabilities are unverified. If an aggregator is chosen, it is one adapter with per-method behaviour documented; Scanpay still owns the ledger, payment lifecycle, evidence and reconciliation.

**Adapter certification (per provider, before enablement):** written contract confirmed; capability matrix completed and F1–F15 (00 §4) pass against the provider sandbox or documented compensating controls; stop rules recorded; statement import and reconciliation proven; runbook written. A provider is enabled per environment and user group by configuration only after this passes.

Each adapter reads its versioned capability declaration (00 §4 matrix; `payments.provider_capabilities` in 04) and applies that provider's ambiguous-dispatch rule (F13). A shared trait does not imply shared guarantees. For cards, the partner's authorization and capture model, voids, refunds, chargebacks, 3-D Secure, tokenization and PCI DSS scope are decided before the card sub-gate opens.

### Collection sequence

1. **T1** — intent → `submitting`, request reference saved, attempt `prepared`. Commit.
2. Call the provider with that reference (outside any transaction).
3. **T2** — acknowledged → `pending_customer`, `next_check_at` set. Documented rejection → `failed`. Timeout or unknown → `uncertain`, query job scheduled.
4. Callback arrives → store raw callback, return 200, enqueue verification. The callback is a hint.
5. Verification job queries the provider by the same reference. A definite outcome is written as immutable evidence (**T3**).
6. **T4** — apply evidence: state change, journal entry, projections, outbox, all at once (00 §3). Still pending → reschedule with backoff.
7. Stop rules reached without a definite outcome → `under_review` with an ops case. Automation never ends by marking a payment failed.

### Callback security

- An unguessable URL path and TLS are hygiene, not authentication. Callbacks must arrive through the edge over TLS.
- If MTN offers signatures, mutual TLS or IP allow-listing, all available mechanisms are enabled.
- Regardless, a callback alone never changes a financial state (PAY-12).
- Intake follows 00 §4 (Callback intake): authenticated callbacks are stored, then answered 2xx; storage failure returns 5xx; unauthenticated callbacks are quarantined, answered 401 and never trigger queries.

### Payouts (disbursements)

Same pattern: reserve in the ledger, store reference, call, verify by query, then confirm or release. A payout is never `paid` without a verified MTN success.

### Reconciliation

Daily import of MTN statements or transaction reports (format to confirm), matched on provider reference and amount; mismatches open reconciliation cases in the finance domain (02 §4). A statement line is evidence; it never itself changes a payment's state (C3 Open).

## 4. Security, privacy and compliance

G0 cannot exit until every item in this section marked G0 is implemented and verified; security is a release gate, not a later hardening phase.

### Controls

| Area | Requirement | Gate |
| --- | --- | --- |
| Secrets | All credentials in a managed secret store; existing secrets assumed exposed and rotated during rebuild; secret scanning in CI | G0 |
| Transport | TLS 1.2+ everywhere, HSTS; internal traffic encrypted | G0 |
| Data at rest | Database and object storage encrypted; KYC documents with separate keys and access logging | G0 |
| Authentication | OTP for registration/new device; passcode (Argon2id) or device biometric key; short-lived access tokens + rotating refresh tokens bound to device | G0 |
| Step-up | Re-authentication for payout destination changes, large payments, role changes. **Built for TEAM-05 (19 Dec 2026):** a fresh device signature bound to one command and its idempotency key, consumed by it once, within 2 minutes (§4) | G1 |
| Authorization | Policy check per action; tenant filter from membership; tested by cross-tenant test suite | G0 |
| Rate limiting | Per IP, per phone, per user on auth, OTP, payments and resolve endpoints. **Built 19 Dec 2026:** every request with a bearer token counts once against its user and, once an organization is selected, the organization; every request with a cashier token against its terminal and its organization; in a one-minute window. Past any one quota the request gets `429 rate_limited` with `Retry-After`, does nothing, and counts against nothing, so one runaway terminal can't use up its organization's quota. **Quotas, accepted by Mwapsam (owner) 19 Dec 2026:** 120 a minute per user, 120 per terminal, 1,200 per organization. The counts live in each API process's memory: each instance counts on its own, and a restart clears them; they protect the service from runaway clients and are not a security boundary. Also built: OTP per phone, enrollment codes per address, and (19 Dec 2026) **sign-in per client address**: requesting a code, verifying one and refreshing a session are each counted per address, every request before its body is read, in a ten-minute window; past the quota, `429 rate_limited` with `Retry-After`, and nothing is sent, checked or stored. An IPv6 client counts by its /64. **Sign-in quotas, accepted by Mwapsam (owner) 19 Dec 2026:** 30 code requests, 60 verifications and 120 refreshes per address in ten minutes. Many mobile users can share one public address (carrier-grade NAT), so these quotas are set well above one person's use. The client address comes from `API_TRUSTED_PROXIES` (addresses or CIDR ranges): the first `X-Forwarded-For` entry from the right that isn't a trusted proxy; without them, the TCP peer. Behind an edge and a container gateway, both must be listed, or every client counts as one address | G0 |
| Input handling | Strict typed deserialization; size limits; file type and malware checks on uploads | G0 |
| Logging | No PINs, OTPs, tokens, full documents or secrets in logs; PII masked | G0 |
| Audit | Append-only audit log for privileged and financial actions (04 §5) | G0 |
| Admin access | SSO + MFA, least privilege, dual approval for money-moving actions | G0 |
| Dependencies | `cargo audit` / `cargo deny` in CI; pinned lockfiles; SBOM per release | G0 |
| Testing | Threat model for payments; external penetration test before pilot | G5 |
| Credentials and recovery | Passcode (Argon2id) or passkey/device key; biometrics only unlock the device key and are never sent or stored; OTP for registration and new devices; recovery requires verified number plus a support check and revokes all sessions | G0 |
| Ownership and payout changes | Owner step-up plus independent approval; payouts to a new destination held until approved. **Ownership inside a business (decided by Mwapsam 19 Dec 2026; 01 TEAM-05):** the independent approval is another active Owner's, never the requester's; a sole Owner promotes alone with an action-bound step-up and an audit record, and that exception never applies once a second Owner exists. Scanpay operations approval stays the rule for material business changes under KYC-06 (02 §5) | G1 |
| Callbacks | Every authentication mechanism the provider offers is enabled; callbacks never change financial state without query-verified evidence | G0 |

### Privacy and data protection

- Data catalogue per column: purpose, sensitivity, retention class, deletion rule.
- Minimum collection: no contact-list upload without explicit opt-in; no location tracking.
- Account closure: personal data deleted or anonymised per retention class; financial records kept for the legally required period.
- **Obligations to validate (owner: legal/compliance):** Zambia's Data Protection Act (2021) registration and data-subject rights; Bank of Zambia payment-systems requirements for Scanpay's role; AML/CFT obligations for business onboarding; MTN merchant and aggregator terms; ZRA requirements before any Smart Invoice integration. This document does not assert which apply.

### Authentication and account-recovery protocol (P0-6)

The values below are proposals to confirm with security before G0 passes; the structure is required.

| Area | Requirement |
| --- | --- |
| Credential model | One device-bound key pair per installed app, created at enrollment and held in the platform keystore. Biometrics or the app passcode only unlock it locally; the server stores the public key, never biometric data. A passcode is a local unlock factor, not a server password. |
| Enrollment | Phone OTP (single use, short expiry, e.g. 5 minutes; at most 5 attempts) → device key registered → session issued. A new device triggers a security notification to existing devices. |
| Sign-in | Server sends a random challenge; the device signs it with its key; the signature is bound to challenge, device ID and expiry. |
| Sessions | Short-lived access token; refresh tokens bound to the device and rotated on every use. Reuse of a spent refresh token revokes the whole session family (replay detection). |
| Step-up | Fresh challenge signature with user presence, enforced server-side, for payments above a threshold, payout destination changes, role changes, new-device approval and recovery. Each step-up is bound to one command and its idempotency key and consumed by that command once (CR-5). |
| Lockout | Progressive delays on OTP and challenge failures; temporary lock after repeated failures; notification to the user. |
| Device revocation | User (from another device) or support can revoke any device; its keys and sessions are invalidated immediately. |
| Recovery | Lost device: OTP to the registered number plus a waiting period (e.g. 24–72 hours) with notification, before payouts and destination changes unlock. During the wait, existing payout destinations are frozen. |
| SIM-swap / takeover | A number change or recent SIM swap (if a carrier signal is available) forces the waiting period and freezes payouts. Merchant owners recovering an account need ops verification against KYC records. |
| Support role | Support can start recovery and revoke devices. Support can never set credentials, skip the waiting period or change a payout destination without second-person approval; every action is audit-logged. |
| Logout / uninstall | Local keys are deleted and the device is revoked server-side on logout; tokens left on an uninstalled device expire and cannot be refreshed. |

**Built (17 Dec 2026): enrollment and refresh.** Scoped by Mwapsam the same day; every value below is **Proposed** until security confirms it before G0.

- **Endpoints and refusals.** Every error body is `{code, message, request_id}`.

  | Endpoint | Success | Refusals |
  | --- | --- | --- |
  | `POST /v1/auth/otp` `{phone}` | `202 {challenge_id, expires_in}` | `400 invalid_request`, `400 invalid_phone`, `429 otp_cooldown` (`Retry-After: 60`), `429 rate_limited` (`Retry-After: 3600`), `503 otp_unavailable`. The same answer for every number; a code is sent only to a number that may sign in (below) |
  | `POST /v1/auth/otp/verify` `{challenge_id, phone, code, device_public_key, device_proof, display_name?}` (`display_name` required for a new user) | `200 {user_id, session_id, new_user, access_token, access_expires_in, refresh_token, refresh_expires_in}`, `Cache-Control: no-store` | `400 invalid_request`, `400 device_key_invalid`, `400 display_name_required` (right code, new user, no name: nothing kept, the code stays unused), `401 otp_invalid` (one answer for a wrong, expired, used or unknown challenge, and for a new number that may not sign up), `429 otp_locked`, `403 account_unavailable` |
  | `POST /v1/sessions/refresh` `{refresh_token}` | `200`, same body as verify | `401 unauthenticated` for anything else (spent, expired, revoked, malformed) |

- **Values.** OTP: six digits, valid 5 minutes, 5 attempts, one code per phone every 60 s and five per hour (enforced in `shared.request_otp`, migration `20261217000014`). Access token 15 minutes; refresh token 30 days, absolute for the family (rotation never extends it). Per-address limits are the edge proxy's.
- **Token format.** Access and refresh tokens are 32 random bytes, base64url without padding; only their SHA-256 is stored. Phones and codes are stored as HMAC-SHA256 under `AUTH_HASH_KEY` (base64, at least 32 random bytes; required at startup).
- **Device key.** ECDSA P-256; the public key is sent as SPKI DER (base64). Enrollment proves possession by signing `scanpay-enroll-v1:{challenge_id}` (DER signature, base64); the proof is checked before the code is spent.
- **Connecting a terminal (slice 2b, built test first 27 Dec 2026; decided by Mwapsam 27 Dec 2026).** **Built test first (27 Dec 2026, slice 2b):** a code is 6 digits for one till, shown with its branch's connect reference (5 characters, no 0, O, 1 or I, unique across ScanPay, generated by `shared.new_connect_ref`); the terminal checks both first (`POST /v1/device-enrollment-codes/check`, no token: the business and branch names, the code not used) and enrolls with both, a `name` and a `kind` (`countertop`, `handheld`, `phone`), signing `scanpay-device-enroll-v2:<CONNECT_REF>:<CODE>`. Wrong tries count per client address (30 in 15 minutes, `rate_limited`, `Retry-After: 900`) and per branch: the fifth within 15 minutes (since its reference last changed) cancels the branch's open codes, and new codes are refused `enrollment_locked` for 15 minutes from the latest; an unknown reference is `code_invalid` like a wrong code; 300 wrong tries across ScanPay in 15 minutes is a `security` log signal (Proposed), never a block. The Owner changes a branch's reference (`POST /v1/branches/{id}/connect-ref`, `branch.manage`, audited), which cancels its open codes and ends a pause; `GET /v1/branches` shows it, and `GET /v1/devices` shows each device's name and kind. Migration `20261228000010`, whose self-review was approved by Mwapsam 27 Dec 2026, which merges once CI passes on a pull request, which doesn't exist yet.
- **Code delivery.** A `CodeSender` port in the API. Its one sender is Africa's Talking by SMS, sandbox or live (owner, 18 Dec 2026): `AFRICAS_TALKING_API_KEY`, `AFRICAS_TALKING_USERNAME` and an optional `AFRICAS_TALKING_SENDER_ID` (`crates/infra/sms`). As in Africa's Talking's official SDKs, username `sandbox` selects the sandbox host and any other username that live app, so switching is configuration only. The request is a form-encoded `POST` to `/version1/messaging` with a `User-Agent` (the gateway answers 403 without one), built from those SDKs because the documentation site refuses automated reads. A message counts as sent only when the HTTP answer is 2xx **and** the one recipient's `statusCode` is 100–102: the sandbox answered an invalid number with HTTP 201 and `statusCode` 403 (checked 18 Dec 2026), and anything unrecognised is not sent. The sandbox reaches only Africa's Talking's simulator, so config refuses username `sandbox` in production, and refuses Africa's Talking together with `AUTH_LOCAL_OTP_CODE`. Send timeout 10 s (Proposed); a failed send is logged and not reported, because the code is sent after the answer (closed sign-up, below; it answered `503 otp_not_sent` until 27 Dec 2026). Message text (Proposed, owned by 03): "`<code>` is your Scanpay sign-in code. It expires in 5 minutes. Never share it." Before live use with real users: confirm the data-protection position on sending phone numbers to Africa's Talking (Open; owner). With no sender configured the OTP endpoint answers `503 otp_unavailable` and stores nothing. `AUTH_LOCAL_OTP_CODE` gives a fixed code only when `SCANPAY_ENV=local`, and config refuses it anywhere else. Codes, tokens, phones and the API key are never logged; a failed send logs its kind and HTTP status only.
- **Closed sign-up (slice 1a, built test first 27 Dec 2026; ScanPay registers businesses, decided by Mwapsam 27 Dec 2026).** A number may sign in only if it is a user's verified number or holds a pending, unexpired organization invitation, ScanPay staff invitation or founding claim (`shared.phone_may_sign_in`, a definer function owned by `shared_auth`; organization's invitations come through `organization.pending_invitation_phones_v1`, which only `shared_auth` reads; migrations `20261228000004`–`0005`). `POST /v1/auth/otp` stores a challenge and applies the per-phone limits for every number alike, and sends the code only to such a number, in a task of its own after the answer, so neither the answer nor its timing tells anyone whether a number is known; a failed send is logged and not reported (the person asks again after the cooldown). This also avoids paying for texts to random numbers. `POST /v1/auth/otp/verify` creates a user only for such a number (`otp_invalid` otherwise) and only with a `display_name`; a right code with no name answers `display_name_required` and rolls back, so the same code works again. Only someone holding the right code sees that answer.
- **Refresh.** Rotation under `FOR UPDATE`, so concurrent refreshes with one token rotate once. Reusing a spent token revokes the whole family and is logged on the `security` target (ids only).
- **Step-up (built 19 Dec 2026; TEAM-05 and CR-5, decided by Mwapsam; migration `20261219000008`, self-review approved by Mwapsam 19 Dec 2026).** `POST /v1/sessions/step-up/challenges` takes the command kind (`action`: `change_member_role`, `invite_member` or `decide_approval`) and the idempotency key the command will carry (`request_key`), and returns a challenge sealed with an HMAC under the server key over the session, the session's organization, the action and the key; it lasts 2 minutes and stores nothing. `POST /v1/sessions/step-up` takes the challenge, the same action and key, and the session's sign-in key's signature over `scanpay-step-up-v2:<action>:<request_key>:<challenge>`; it records one `step_up_results` row whose id is the challenge's (a challenge is used once) and which expires with the challenge. The command consumes it inside its own transaction through `CommandTx::consume_step_up`, which calls `shared.consume_step_up`: only for the same user, session, organization, command kind and idempotency key, while the session and its sign-in key are live, once. Consumption happens after the savepoint, so a refused command leaves the step-up unconsumed, and a replayed command returns its stored result without consuming another. A session with no organization is refused `organization_not_selected`. No step-up command is gated on it yet: TEAM-05's approval flow is next.
- **Not built yet:** challenge-signature sign-in on a registered device, logout and device revocation (`DELETE /v1/sessions/{id}`), the new-device notification, lockout notifications, refresh-token binding to a device signature, recovery.

### Legal and provider conditions (Phase 5; replaces the BoZ sandbox controls)

The exact controls depend on the conditions in the legal confirmation (V6) and the provider approvals (V7 and equivalents). The system is built so that they are configuration, not code changes.

- **Limits and eligibility:** defined in the organization domain (limit definitions, limit requirements, eligibility decisions; Organization 0.4 §4) and enforced by payments, which reserves limit capacity atomically when a request is created; changes need a second staff approver and are audit-logged.
- **Disclosures and consent:** versioned disclosure text served by the API; consent recorded with version and timestamp.
- **Reporting:** reports a regulator or provider requires are generated from source data and stored immutably with their query and data hash.
- **Monitoring:** dashboards for pilot volume against approved limits; alerts before a limit is approached.
- **Access:** pilot configuration changes restricted to named roles with MFA.
- **Deployment:** pilot cohort, enabled providers and limits set per environment through reviewed configuration; nothing outside the approved scope is enabled in production.
- **Exit:** the system can stop new pilot activity while still serving history, receipts, refunds and complaints.
- **Initiation switch:** a server-side flag, off by default in every environment, gates customer transaction initiation. Turning it on in production needs two named approvers after G5 (00 §8).

### Database access and tenant context (P0-2)

- Services connect as `scanpay_app` or `scanpay_worker` and cannot write ledger tables directly; all money moves through owner-role transition and posting functions (00 §5, 04 §3).
- Each domain has its own schema and producer role and writes only its own tables. Each request transaction sets `SET LOCAL app.organization_id` (and `app.user_id` where needed) after authorization, never from a request field. Row-level security, forced on every base table, reads these settings. Other domains read only through owner-privilege contract views and functions (Organization 0.4 §7.2). Limit stated plainly: the database cannot authenticate these settings, so row-level security protects against application mistakes, not compromised backend code (Workflow 0.3 §2.1).
- Adversarial integration tests run as the real service roles in CI against real PostgreSQL.
- How every transaction sets its role and tenant context, and the order of authorization, command key, locks, audit and outbox: "Transaction primitives" below (TX-1 to TX-12, Proposed).

**Time and failure rules (from Baseline 2.0 drafts):**

- Every command captures one evaluation instant with `clock_timestamp()` after taking its locks and uses it for every time check; `now()`, which is fixed at transaction start, is never used in a check (Workflow 0.3 §2.1).
- Errors are classified: business refusals are stored after rolling back to a savepoint; serialization failures, deadlocks, timeouts and connection loss roll back the whole transaction (Organization 0.4 §3.8).
- Where a transaction duration bound is used (Workflow 0.3 §6.0): PostgreSQL 17's `transaction_timeout` ends the whole session, can fire mid-statement, and when set with `SET LOCAL` mid-transaction counts from the `SET`, not from `BEGIN` (observed on 17.10, 21 Oct 2026). Clients treat the resulting connection loss as an unknown outcome and check the command key.

### Transaction primitives: `CommandTx` and `ReadTx` (Draft 0.1, Proposed, 17 Dec 2026; not reviewed)

This is the implementation specification for the guarantees in 04 §8.0.8. 04 §8.0 says what the shared domain guarantees; this subsection says how the application and the database enforce it. Review them together: the security review checks that these rules really deliver what 04 §8.0 claims. Nothing here decides anything that belongs to **ADR-017** (database roles), **ADR-019** (audit and outbox grants), **ADR-018** (device and cashier sign-in) or **DEC-31** (permissions). Where this draft depends on one of them, TX-12 says so and gives the safe default. Nothing here is implemented.

#### TX-1 Purpose and boundaries

- `CommandTx` and `ReadTx` are the **only** way domain code reaches PostgreSQL. Every API handler, worker job handler and outbox consumer uses one of them.
- Domain code never receives a pool, a connection or an unwrapped `sqlx::Transaction`. It receives `&mut CommandTx<D>` or `&mut ReadTx<D>`, where `D` is the domain, and runs its own `&'static str` queries through them. The wrapper exposes no method that runs `SET`, `RESET`, `SET ROLE` or `set_config`.
- Only `apps/migrate` connects outside these types, as `scanpay_migrator` (ADR-017).
- **Where the types live: a small dedicated crate (TX-12 item 1, decided 17 Dec 2026 by Mwapsam).** It holds only `CommandTx`, `ReadTx` and `Authenticated`, and depends on sqlx and `scanpay-types`, never on `crates/infra/*`. Domain crates depend on it. The crate opens the handles itself, from a pool only the binaries hold; `scanpay-db` alone creates the pool, connects and checks the role; the transaction crate never connects, and is the only place that begins a transaction and sets its role, tenant context and timeout (refinement **decided 17 Dec 2026 by Mwapsam**: a constructor called from `scanpay-db` would have to be public to every crate, so it protected nothing; a dependency from the transaction crate on `scanpay-db` was rejected because it breaks this item's rule). Built as `crates/tx` (`scanpay-tx`): `ReadTx`, then `authenticate` and `CommandTx` for commands that come before an organization exists (17 Dec 2026); then `CommandTx::run_platform` (27 Dec 2026) for ScanPay staff commands in no organization (keyed to the user, audited with no organization, no events), `run_system` (18 Dec 2026) for system commands, which an event triggers with no user: they run as the domain's producer with only the organization context, are keyed by the triggering event's id (Organization 0.4 §5.0) in that domain's `command_keys`, and record `actor_kind = 'system'` with the event as causation. Commands by a member authorize against organization's `member_permissions_v1` (built in migration `20261218000000`) and come next. The CI dependency check enforces the direction: domains → transaction crate, never domains → infra.
- **CI rule, mechanical:** a check fails the build if any crate under `crates/domains/` contains `SET ROLE`, `RESET`, `set_config`, `app.organization_id` or `app.user_id` in its SQL. Only the transaction crate may contain them.

#### TX-2 `CommandTx` lifecycle

1. **Authenticate**, outside the transaction. This resolves the caller to server-side records only: a user session, or a device credential plus an active cashier session (04 §8.0.3). The result is an `Authenticated` value holding `user_id`, `device_id` (POS), `cashier_session_id` (POS) and `organization_id`. **`organization_id` is taken from the server-side session or device record, never from the request.** A business-workspace session gets its organization only from `select_organization` (R-01, decided 17 Dec 2026: the organization is bound to the session); a session without one reaches no tenant data. A POS request takes it from the device record, and the cashier session must belong to the same organization.
2. **Begin** the transaction, at READ COMMITTED unless the command declares SERIALIZABLE (for example Baseline 2.0's Finance-membership rule).
3. `SET LOCAL ROLE <domain>_producer` (TX-4).
4. `SET LOCAL transaction_timeout` (TX-6).
5. `SET LOCAL app.organization_id` and `app.user_id` from the `Authenticated` value (TX-5).
6. **Authorize, inside the transaction**, before any domain operation (TX-5). Failure ends the transaction with a refusal. No `CommandTx` handle exists until it succeeds.
7. **Insert the command key**, then `SAVEPOINT command` (TX-7). A duplicate returns the stored outcome and ends.
8. **Lock**, in the domain's declared order, then capture `t_eval = clock_timestamp()` (TX-6).
9. **Run** the domain command through the handle.
10. **On success:** write the result to the command key row, the audit record and the outbox rows (TX-9), then commit.
11. **On a business refusal:** `ROLLBACK TO SAVEPOINT command`, store the refusal on the command key row, write the refusal audit record where required, then commit (TX-8).
12. **On an infrastructure error:** roll back the whole transaction (TX-8).

The API is typed so the steps can't be skipped or reordered. `begin` returns a handle only after steps 2–6, and `commit` requires the outcome, the audit entry where the command is marked sensitive, and the events. A handle dropped without `commit` rolls back.

> **Why authorization runs inside the transaction** (R-11, decided 17 Dec 2026; 04 §8.0.8 follows this order): the check and the command use the same connection, role and organization context, and a refusal can be audited in the same transaction (TX-8). The organization context set in step 5 comes only from the server-side session record in step 1. No request field can set it, and no domain code runs before step 6 succeeds.
>
> **What revocation guarantees** (R-04, decided 17 Dec 2026): a suspension or revocation committed **before** a command's authorization check refuses that command. A command already past its check may still complete; at READ COMMITTED nothing stops it. The window is bounded by the transaction timeout (TX-6, Proposed 5 s), and shared ends the user's cashier sessions when it consumes the membership event. No Phase 1 command moves money out of a business or grants access. Locking the membership row (it needs UPDATE on organization's table, which breaks one-writer) or SERIALIZABLE on both sides is revisited for Phase 2 refunds if DEC-37 asks for it. Tested by `tx_10`.

#### TX-3 `ReadTx` lifecycle

1. Authenticate as in TX-2 step 1.
2. `BEGIN READ ONLY`, then `SET LOCAL ROLE`, `SET LOCAL transaction_timeout` and the organization context, from the `Authenticated` value only.
3. Authorize the read (DEC-31) inside the transaction.
4. Domain code runs queries through `&mut ReadTx<D>`, which has no commit-with-outcome method and no write helpers.
5. End with commit, or roll back on any error.

- **Tenant reads need context.** A tenant-scoped read without an organization context is a programming error, refused by the type. In the database it returns no rows (TX-5).
- **A `ReadTx` can't become a write.** The transaction is READ ONLY from its first statement, and the type offers no way to change it.
- Reads use the domain's producer role inside the READ ONLY transaction; there are no separate reader roles (ADR-017 A4, accepted).

#### TX-4 Role establishment (ADR-017, accepted 17 Dec 2026)

- The API logs in as `scanpay_app` and the worker as `scanpay_worker`. Neither has table privileges of its own (ADR-017 option B: producer roles granted `WITH INHERIT FALSE, SET TRUE`).
- Each transaction runs `SET LOCAL ROLE <domain>_producer` for the one domain `D` its type names. A command never switches domain mid-transaction. Cross-domain effects go through the outbox or a contract view.
- `SET LOCAL` ends with the transaction, so a pooled connection goes back to the pool as the login role, with no privileges and no tenant context.
- A transaction that forgets its role has no privileges and fails closed (`42501`).
- **Authentication lookups** (before any organization context) go only through `SECURITY DEFINER` functions owned by `shared_auth` (ADR-017 A2). **Platform workers** run as `shared_dispatcher` and `shared_job_runner`, which read across organizations and update progress columns only (A3).
- **The role bootstrap is built** (17 Dec 2026): `ops/postgres/bootstrap.sql`, run by the compose init script locally and by `docs/runbooks/database-roles.md` on servers. ADR-017's gate tests are in `crates/infra/db/tests/roles.rs` and run in CI against PostgreSQL 17. Local development connects as `scanpay_app`. The API and worker refuse a superuser or BYPASSRLS role in every deployment, and refuse a login role that owns, or is a member of a role that owns, a schema or table; `DATABASE_ALLOW_PRIVILEGED_ROLE` is removed (17 Dec 2026). Tests that need domain tables (another schema refused with `42501`, append-only refused, contract views filtered) join with the first tables.

#### TX-5 Tenant context and authorization

- `app.organization_id` and `app.user_id` are set only by the transaction crate, only with `SET LOCAL`, and only from an `Authenticated` value built from server-side records.
- **Every RLS policy reads the setting with `current_setting('app.organization_id', true)`.** A missing setting is NULL, the comparison is never true, and no tenant row is visible or writable. On a pooled connection that once had the setting, it reads as `''` instead, so every policy and view reads it as `nullif(current_setting(…, true), '')::uuid`; a bare `::uuid` would raise `22P02` (fixed in migration `20261217000013`; checked for every policy and view by `crates/infra/db/tests/context_reset.rs`). A missing setting never raises an error that someone could catch and route around. Tested by `shr_01`.
- **Membership authorizes the cashier session** (04 §8.0.1). A valid user credential alone never authorizes anyone to operate an organization's till:

| Check (every POS command, inside the transaction) | Refusal |
| --- | --- |
| The device is `active` | `device_revoked` |
| The device's organization, the cashier session's organization and the session's `organization_id` are the same | `organization_mismatch` (also audited as a security signal) |
| The cashier session is `active` on this device and not expired | `session_not_active` |
| The user has an **active** membership in that organization (organization's membership contract view) | `membership_inactive` |
| The membership's role permits the command (DEC-31) | `not_permitted` |

- **Suspended or revoked membership:** a later command on an existing cashier session is refused `membership_inactive`. organization publishes the membership change, and shared ends that user's cashier sessions in that organization when it consumes the event. The per-command check is the guarantee; ending sessions on the event is cleanup.
- **Organization suspended or closed:** every command except the reads DEC-31 allows is refused `organization_inactive`.
- **Business-workspace member commands (built 18 Dec 2026, `CommandTx::run_member`; decided by Mwapsam, codes Proposed):** checked in this order inside the transaction, as the domain's producer with the session's organization and user as context: a session with no organization is refused `organization_not_selected` before anything runs; no live membership, or a suspended one, `membership_inactive` (05 governs here: Organization 0.4's ORG-04 says "not found" and is listed for its owner to update); the organization not `active`, `organization_inactive`; the permission not held by the member's role, `not_permitted` (DEC-31, through `organization.member_permissions_v1`); a permission with `requires_step_up`, `step_up_required` until CR-5 is built (fail closed; none is flagged today). A command marks itself sensitive with `Command::sensitive()`; its authorization refusals are then audited (TX-8, R-05). Tested in `crates/tx/tests/member_command.rs`, including `tx_03` and `tx_10`.
- **POS commands (built 18 Dec 2026, `authenticate_cashier`, `CommandTx::run_pos`, `ReadTx::begin_pos`; a session started with the member's own token or, since slice 1, a PIN):** a POS request carries the cashier token, which `shared.cashier_by_token` resolves to a live cashier session (active, within 12 hours and 2 idle hours, on an active device, for an active user); the organization comes from that session. Inside the transaction, through `shared.cashier_session_v1`: the device not `active`, `device_revoked`; the session no longer active and live on this device, `session_not_active`; then the member checks above. `organization_mismatch` can't arise: the token binds one organization and the view shows only that organization's sessions. The audit record names the user, the cashier session (`session_ref`) and the device (`device_ref`). Tested in `crates/tx/tests/pos_command.rs`.
- **Starting a cashier session** applies the same checks, minus the session check, before the session row is created.
- **PIN sign-in at a shared till (built 27 Dec 2026, slice 1, `CommandTx::run_terminal`, `ReadTx::begin_device`; ADR-018):** no token. The till asks for a challenge (`POST /v1/devices/{id}/challenges` with no token) and signs it with its enrolled key; `shared.terminal_device` gives the device's organization, which is the only organization the request can reach. The same challenge reads the sign-in list (every active member with `till.operate`; names through a policy limited to the context organization's members) and starts the session, which uses it up. Before the command, in its own transaction so a wrong PIN's count stands: the till's pause (ten wrong PINs within 15 minutes, then 15 minutes, `pin_rate_limited` with `Retry-After`, Proposed), whether the user can operate tills there (`pin_invalid` if not, counted on the till only, so a till can't lock another organization's member's PIN), then the PIN against its argon2id hash keyed with `PIN_PEPPER` (`pin_not_set`, `pin_locked`, `pin_invalid`; the fifth wrong in a row locks only the PIN). Then the command runs as that member in the device's organization with the member checks above, audited with the device and no user session. A person sets their PIN with `POST /v1/me/pin` within 15 minutes of an SMS sign-in; easy PINs are refused. The PIN, its hash and the pepper are never logged, traced or audited. A till's tokenless requests share a per-address limit (240 in 10 minutes, Proposed) besides the counts in the database.
- **A sole Owner's number moved by ScanPay staff (built 2 Jan 2027, slice S; decided by Mwapsam 27 Dec 2026):** two staff members holding `manage_owners`, the document checked in person. `shared.move_owner_number` makes the change in the approval's transaction and checks for itself that the approver is the second person. A sign-in holds the number it used, and selecting a business holds its session, so neither outlives the move. Both numbers, and the other Owners, are texted after the answer, all at the same time; a text that certainly wasn't sent is tried up to three times in about a minute (Proposed), and a failure is logged without the number. Staff actions need no step-up (approved by Mwapsam 2 Jan 2027), as other staff actions today.
- **A restaurant's guest (built 2 Jan 2027, V32 M3, `CommandTx::run_guest`, `ReadTx::begin_guest`):** no sign-in and no permission. What the request presents names the organization: a table's code (128 random bits, in the QR, replaceable at any time) or a token the guest's phone makes (256 random bits; only its SHA-256 is stored). Each is looked up alone, through a read policy that shows that one row; the command then runs in that row's organization and checks under its locks that the code still works or the sitting is still open. Both travel in headers, never in an address, and are never logged; the audit names the phone's random id. A guest reaches their own table's orders and bill, and can start or record no payment. Limits (approved by Mwapsam 2 Jan 2027: 600, 120 and 30 requests a minute) are per address, code and phone, in each instance's memory, and never use up the organization's quota. Anyone holding the code can order, so staff confirm each phone's first order; until then the phone is shown nothing of the table's bill, and at most ten such orders wait at a table (approved by Mwapsam 2 Jan 2027). A working code for elsewhere sent with a used token refuses the order.
- **A manager's PIN at a till (built 27 Dec 2026, slice 2; ADR-018):** at a till where a cashier is signed in, a command may carry `approver: {user_id, pin}` with the till's cashier token. Shared checks and counts the PIN on that till exactly as a PIN sign-in does (`shared::db::pin::check_at_till`, before the command, in its own transaction) and builds `Terminal::at_till`; the command then runs as that member through `CommandTx::run_terminal`, which also checks, inside its transaction, that the till's cashier session is live and its device active (`session_not_active`, `device_revoked`), then the membership and the command's permission. Keyed to the member; the member is part of the fingerprint, so another member's PIN with the same key conflicts. Audited with the member, the till's cashier session (`session_ref`) and the device. The PIN is sent with the one command it authorizes, so no step-up result is stored. Built for workflow's approval decisions and retail's `record_return`.
- **Unlocking a PIN at a till (built 27 Dec 2026, slice 2 part 3; ADR-018; rules decided by Mwapsam 27 Dec 2026):** `POST /v1/devices/{id}/pin-unlock`: at a connected till, with nobody signed in, the till's signed challenge and a Manager's or Owner's own PIN (checked and counted on that till) unlock another member's locked PIN (`till.manage`, audited with the approver and device); Managers unlock Cashiers and other Managers, only an Owner unlocks an Owner (`not_permitted`), nobody unlocks their own (`own_pin`), and a sole Owner sets a new PIN on their own phone; `member_not_found`, `pin_not_locked`. The till proves itself as for the sign-in list; the approver's PIN is checked and counted by shared's `verify` step before the command, which runs through `CommandTx::run_terminal` with `Terminal::after_pin_check` (no cashier session). The lock clears through `shared.pin_unlock`, a `shared_auth` definer that refuses one's own PIN and anyone who isn't a live member of the context organization who can operate tills. The PIN and the challenge stay out of the fingerprint.
- **Residual risk (stated plainly):** compromised application code holding `scanpay_app`'s credentials can change `app.organization_id` or `SET ROLE` to any producer role within its own transaction. RLS and the role layout protect against application mistakes, not compromised code (ADR-017). The trust boundary is the authorization step. The mitigations are code review, the CI rule in TX-1, least-privilege credentials, and audit records written by the same transaction.

#### TX-6 Time, locking and concurrency

- **One evaluation instant:** `t_eval = clock_timestamp()`, captured after the locks and used for every time check in the command. `now()` is never used in a check.
- **Lock order:** each domain declares one fixed order for the rows its commands lock: aggregate type in a documented rank, then id ascending. A command takes locks only in that order, so two commands of the same domain can't deadlock on each other.
- **Isolation:** READ COMMITTED by default with explicit row locks. SERIALIZABLE only where a command declares it.
- **Transaction timeout:** `SET LOCAL transaction_timeout` (Proposed default: 5 s for API commands; per-kind for jobs). PostgreSQL ends the whole session when it fires, and counts from the `SET` (§4 "Time and failure rules"). The caller sees an unknown outcome and checks the command key.
- **Retries:** serialization failures (`40001`) and deadlocks (`40P01`) roll back everything, key included. `CommandTx` retries the whole command automatically, bounded (Proposed: 3 attempts with jitter), before answering. Any other infrastructure error goes back to the caller as retryable with the same idempotency key.
- **Handlers can be re-run** (R-09, decided 17 Dec 2026): a command handler has no effect outside its transaction (no HTTP calls, messages, files or shared in-memory state). External effects go through the outbox or a job. The handler receives only the `CommandTx` handle, so it has nothing else to call, and it must be safe to run again from the start. Tested by `tx_11`.

#### TX-7 Idempotency

This applies the existing rule (§2 "Idempotency") inside the transaction:
- **Scope:** each domain's `command_keys` table, UNIQUE (`organization_id`, `command_kind`, `key`). A key used by another organization never collides and never leaks a result. **Commands that run before an organization exists** (`create_organization`) are keyed to the authenticated user instead: UNIQUE (`user_id`, `command_kind`, `key`), with the same request fingerprint and stored outcome. The organization, its key record, audit record and outbox event are written in one transaction; later commands use the organization scope (decided 17 Dec 2026 by Mwapsam). For POS sales the key is the device-generated sale id.
- **Insert first:** `INSERT … ON CONFLICT DO NOTHING RETURNING`, before any other effect.
- **Concurrent duplicates:** a second transaction with the same key waits on the unique index until the first ends.
  - If the first committed, the second finds the stored row and returns its outcome: the result, or the refusal. It never executes.
  - If the first rolled back, the second proceeds as the only execution.

  This gives exactly one execution (`shr_04`).
- **Same key, different request:** the fingerprint (a versioned hash of the canonical request) is compared, and a mismatch is refused with `409 idempotency_conflict`.
- **Replay** returns the stored outcome (`shr_05`, `shr_06`). Phase 5 provider operations may instead return `202` with a status URL while a provider call is pending (§2, rule 4).
- **Retention:** N12.

#### TX-8 Refusals and rollback

| Outcome | What happens | Stored? |
| --- | --- | --- |
| Business refusal (a domain rule says no) | `ROLLBACK TO SAVEPOINT command`. The refusal code and response are written to the command key row. The refusal audit record is written for sensitive commands. Commit | Yes: a retry returns the same refusal |
| Authorization refusal (TX-5) | No domain work has run. For sensitive commands and every `organization_mismatch`, the transaction crate (not domain code) inserts the audit record in the same transaction, under the domain's producer role, writes no command key, and commits only that row (R-05, decided 17 Dec 2026). Its organization is the device's for POS requests and the session's otherwise; for `organization_mismatch` the other organization's id is the record's target (`target_type = 'organization'`). Otherwise the transaction rolls back | No: a retry is checked again, because access may have changed |
| Infrastructure error (serialization, deadlock, timeout, lost connection, constraint failure not mapped to a refusal) | Whole transaction rolled back, key included | No: a retry runs afresh |
| Lost connection after commit was sent | Unknown to the caller | The caller retries with the same key and gets the stored outcome |

A constraint failure that a domain maps to a refusal (for example a unique receipt number) is handled as a business refusal only if it happens after the savepoint. Otherwise it's an infrastructure error.

**Refusal audit records (built 19 Dec 2026, defect 6 of the refund staging run; approved by Mwapsam).** For a sensitive command, both kinds of refusal are audited by the transaction crate, never by domain code:
- **The record:** `outcome = 'refused'`, the refusal code, the producer, the actor (kind, user, session, and device for a POS command) and the time.
- **The action is the command kind**, which can differ from the action its success audit uses: a refused `decide_approval` is recorded as `decide_approval`, an accepted one as `approve_request` or `reject_request`.
- **The target is the record the request names by id**, typed as that command's success audit types it, when the command declares one (`Command::target`). It is what the caller sent, which may not exist (a `*_not_found` refusal) or may belong to another organization: the record is still in the caller's organization, and it reveals nothing the caller didn't send. A command whose request names no existing record (creating one, or `record_return`, which names a sale but creates a return) is audited with no target rather than a guessed one. Declared now: `execute_cash_refund`, `decide_approval`, `void_sale`, `revoke_invitation`, `change_member_role`, `change_member_status`, `revoke_cashier_session`, `revoke_device`.
- **A business refusal's audit** is written after the rollback to the savepoint, in the same transaction as the stored refusal: both are kept or neither is, and a failed audit insert is an infrastructure error, so the caller never gets a refusal that wasn't audited. A replay of the same key returns the stored refusal and writes no second record.
- **Business refusals of commands that aren't sensitive** are stored on the command key only, as before. System commands are never sensitive.

#### TX-9 Audit and outbox

- **Atomic:** the audit record and the outbox rows are inserted in the command's own transaction, after the business change and before commit. If either insert fails, the whole transaction rolls back, so no business change commits without them and no event survives a rollback (`shr_07`).
- **Required by type:** a command marked sensitive can't call `commit` without an audit entry. The one audit-only commit is the transaction crate's own, after an authorization refusal (TX-8). Every command declares the events it may emit.
- **Producer permissions:** INSERT only, for the session's organization and its own `producer` value (04 §8.0.7). This is the safe default until **ADR-019** decides. UPDATE and DELETE are denied (`shr_09`).
- **Dispatch:** the outbox dispatcher runs in the worker under its own role (ADR-017, ADR-019). Retry, dead letter and replay follow 04 §8.0.6 (CR-9).

#### TX-10 Security guarantees

| Guarantee | Enforced by | Residual risk |
| --- | --- | --- |
| No unrestricted database access from domain code | Typed handles; CI rule (TX-1) | Code review must catch raw SQL that the CI rule's patterns miss |
| Tenant context only after authentication, from server-side records | `Authenticated` built only by the auth layer; `SET LOCAL` only in the transaction crate | Compromised code can set it (TX-5) |
| No tenant data without context | RLS with `current_setting(…, true)`; forced RLS; runtime roles never own tables (ADR-017) | None known; tested by `shr_01` |
| One writer per schema | Producer roles; `42501` on another schema | ADR-017 accepted; holds once the grants are built and tested |
| Exactly one execution per key | Unique index; insert first | None known; `shr_04` |
| Business change, audit and outbox are atomic | One transaction; typed `commit` | None known; `shr_07` |
| Append-only audit and outbox | No UPDATE or DELETE grants; producers aren't owners; workers update progress columns only (ADR-017 A3) | Depends on ADR-019 |

#### TX-11 Testing

All of these run in CI against real PostgreSQL, as the real login and producer roles, never mocks. Tests from 04 §8.0.9 are referenced, not repeated. **Built 17 Dec 2026** in `crates/tx`: `shr_16`, `tx_02`, `tx_05` and `tx_09`; then, for commands that come before an organization exists (`create_organization`), `tx_01` (compile-fail doc test), `shr_04` to `shr_07`, `shr_19`, `tx_05`, `tx_08` and `tx_11`, with `shr_21` in `scanpay-shared`. The rest come with organization-scoped commands, devices and cashier sessions. Access tokens are 32 to 128 URL-safe characters, hashed with SHA-256 (Proposed, with session issue):

| Test | Covers |
| --- | --- |
| `shr_01`–`shr_03` | Missing context; cross-tenant read and write (TX-5) |
| `shr_04`–`shr_06` | Concurrency, replay, refusal replay (TX-7) |
| `shr_07`, `shr_09` | Atomic audit and outbox; no update or delete (TX-9) |
| `shr_08` | Producer can't write another schema (TX-4) |
| `shr_16` | `ReadTx` can't write (TX-3) |
| `tx_01_no_handle_before_authorization` | The handle can't be built without a passing authorization (type-level, with a compile-fail test) |
| `tx_02_login_role_alone_reads_nothing` | `scanpay_app` with no `SET ROLE` sees no table (ADR-017 test) |
| `tx_03_suspended_membership_refused_mid_session` | `membership_inactive` on an existing cashier session |
| `tx_04_organization_mismatch_refused_and_audited` | `organization_mismatch`; audit record written |
| `tx_05_role_and_context_reset_after_commit` | A pooled connection returns with no role and no `app.*` settings |
| `tx_06_deadlock_retried_once_then_succeeds` | Bounded automatic retry; one execution |
| `tx_07_timeout_gives_unknown_then_replay_resolves` | `transaction_timeout` fires; retry with the same key returns the stored outcome or runs afresh |
| `tx_08_audit_insert_failure_rolls_back_business_change` | No business row, no outbox row |
| `tx_09_domain_crates_contain_no_role_or_context_sql` | The CI rule in TX-1, plus no infra dependency from a domain crate or the transaction crate |
| `tx_10_suspension_committed_before_check_refuses` | A suspension committed before the check gives `membership_inactive` (R-04) |
| `tx_11_retried_command_has_one_effect` | `40001` forced on the first attempt; one business row, one audit row, one outbox row (R-09) |

#### TX-12 Open dependencies

| # | Item | Owner | Safe default until decided |
| --- | --- | --- | --- |
| 1 | **Decided 17 Dec 2026: (a).** Where the transaction types live. **(a) A small dedicated crate** holding only the handle types and the `Authenticated` value, which domains may depend on; `scanpay-db` builds the handles. It keeps the rule that domains never depend on `crates/infra/*`, at the cost of one more crate. **(b) A named exception** letting domains depend on `scanpay-db` for these types only. No new crate, but the boundary rule gains an exception that the CI dependency check must encode precisely. Recommended: (a), unless the engineering lead finds (b) simpler to enforce | Engineering lead | Not built |
| 2 | ADR-017: **accepted 17 Dec 2026** (option B, A1–A7). Reads under the producer role; authentication lookups through `shared_auth` | Mwapsam (engineering-lead and security review still owed) | Not built yet; local superuser only until it is |
| 3 | ADR-019: audit and outbox write grants | Engineering lead + security | INSERT-only |
| 4 | DEC-31: **decided 17 Dec 2026**; permissions in 05 §2 | Mwapsam | — |
| 5 | ADR-018: cashier sign-in method and session lifetimes | Engineering lead + security | Cashier's own user credential; no PIN | **Decided 27 Dec 2026 (Mwapsam): a 4-digit PIN on an enrolled terminal, and a manager's PIN as step-up for one command** (`docs/decisions/2026-12-27-android-design-alignment.md` §3). PIN sign-in is built (27 Dec 2026, slice 1; TX-5 above). A manager's PIN with one command at a till is built for approvals and returns (27 Dec 2026, slice 2; TX-5 above); PIN unlock is not built.
| 6 | Values: transaction timeout, retry count, lock rank per domain | Engineering lead | 5 s; 3 attempts; each domain documents its rank before its first command |
| 7 | N12: command key retention | Product + compliance | Keep all |

### Mobile app security (native Android in Kotlin; requirements for the client repos)

> This repo is the backend only. These rules are listed for the client repos. The backend never relies on them: every rule that matters for money or data is enforced on the server.

- Tokens and device keys are kept in the platform keystore (iOS Keychain, Android Keystore) via secure storage, never in plain async storage.
- Biometrics only unlock the device key; no biometric data leaves the device.
- Certificate pinning is evaluated for the API host; it must allow key rotation.
- Over-the-air updates are signed and restricted to UI changes; payment rules live on the server, so an app update can never change financial behaviour.
- Release builds disable debugging and strip logs that could contain personal data.

### Client networking requirements (Mwapsam as engineering lead, 19 Dec 2026; for the client repos)

From the staging baseline (`docs/engineering/performance-baseline.md`): the network is most of a request's time, so clients must not add round trips.

- Reuse HTTP connections with keep-alive; never open a new TLS connection per transaction (a new connection costs about 0.4 s more on staging).
- Ask for compressed responses (`Accept-Encoding: gzip`, or `br`); an uncompressed 50-sale page takes about 120 ms longer than a compressed one.
- Set sensible timeouts: one for connecting and one for the whole request.
- Treat an interrupted request as an unknown outcome: retry with the same idempotency key (a sale's id is its key), never a new one, so a sale or tender is never duplicated (§2).

## 5. Real-time messaging and calling

**Deferred (POS-first, 15 Dec 2026).** Messaging and calling are not scheduled. The design below is kept as input. When scheduled, text with record cards comes first; media and calls only after a cost estimate and a provider decision.

### G1: text messaging and record cards

- WebSocket gateway inside the API process (Axum WebSocket), authenticated with the session token; one connection per device.
- Messages persisted first (`messaging.messages`), then fanned out to online members; offline members get push.
- Fan-out across multiple API instances via PostgreSQL `LISTEN/NOTIFY` initially; a dedicated broker (e.g. NATS or Redis) only when measurements require it.
- Client message IDs make sends idempotent; delivery and read receipts are separate events.

Record cards (invoice, payment, receipt) are messaging projections keyed by the source record; a card applies an event only if its source version is newer, and refreshes in-between payment states from payments' contract view. A card never shows paid before `payment.verified`.

### G4: voice notes, calls and conferences

- Voice notes: client uploads to object storage via pre-signed URL; message references the media ID. Format and maximum duration to decide (open).
- One-to-one audio/video: WebRTC, signaling over the existing WebSocket, STUN plus TURN relay for restrictive mobile networks.
- Conferences: a selective forwarding unit (SFU) is required; peer-to-peer mesh does not scale past a few participants.
- **Build vs buy (open decision):** self-host (e.g. coturn + a Rust or Go SFU such as LiveKit) vs a managed real-time provider. Decide on data residency, cost per participant-minute, Zambian network performance and team capacity.
- Calls are not recorded by default; any recording requires explicit consent and a retention policy.
- Call quality metrics (setup time, drop rate, relay usage) collected from day one of the G4 beta.

## 6. Performance, observability, operations and ADRs

Targets are set from measurement during G0–G1, not guessed; the first job is to measure baseline and MTN latency separately.

### Performance approach

- SLOs defined per endpoint class (payment create, payment status, history, resolve) with p95/p99 targets agreed after baseline measurement. **Phase 1 provisional targets** (Mwapsam as engineering lead, 19 Dec 2026, end to end at the client): create a sale, tender and read a receipt p95 ≤ 750 ms, p99 ≤ 1,200 ms; the owner's sales list p95 ≤ 900 ms, p99 ≤ 1,500 ms (`docs/engineering/performance-baseline.md`).
- MTN latency tracked as its own metric; Scanpay's own processing time reported separately.
- Load tests (06 §5) at an agreed multiple of expected pilot peak; capacity plan written from results.
- Database: connection pooling, query plans reviewed for every hot query, no N+1 in list endpoints.

### Observability

- Every request and job carries a request ID and, where relevant, payment ID and provider reference in its trace.
- Dashboards: payment funnel by state, age of `uncertain` / `under_review`, callback and enquiry outcomes, reconciliation breaks, error rates, latency.
- Alerts: any ledger invariant failure (page immediately), uncertain payments older than threshold, reconciliation breaks, MTN error spikes, queue backlog.

### Operations

- Environments: local, CI, staging (the simulated provider; the MTN sandbox from Phase 5), production. Infrastructure as code.
- Hosting: Infratel Zambia, for staging and production, in Zambia (ADR-008, decided 28 Dec 2026). Infratel's written confirmation of data locations, network and physical security and the disaster-recovery site is still owed as evidence (06 §2). PostgreSQL is self-managed by Scanpay (decided 21 Oct 2026): Scanpay installs and runs it, including the btree\_gist extension, WAL archiving, point-in-time recovery and backups. Set RPO and RTO targets and prove them with a restore drill.
- Backups: PITR enabled; restore drill before pilot; RPO/RTO targets set in 06.
- Deploys: CI builds a reproducible container; migrations run before rollout; feature flags for gated features; blue-green or rolling deploy.
- Runbooks: restore of a merchant's data (before the pilot), credential rotation, incident communication, offline sync review queue (Phase 3), allocation stuck in "verification pending" (Phase 2+); Phase 5: uncertain payment backlog, MTN outage, reconciliation break, settlement delays, provider termination (MTN 30 days, Zamtel 2 months).

### Durable jobs and outbox

- Jobs are claimed with `SELECT … FOR UPDATE SKIP LOCKED` and a lease; a crashed worker's lease expires and the job is reclaimed.
- Each job kind has `max_attempts` and backoff; exhausted jobs are dead-lettered and alerted, never dropped.
- Workers stop claiming on shutdown signal and finish or release in-flight jobs within a grace period.
- Outbox events are published at least once; every consumer deduplicates by event ID (00 R6).
- CI runs integration tests against real PostgreSQL; backup restoration is drilled on a schedule and before the pilot.
- Every job claim carries a `lease_version` fencing token, and every write checks it plus the expected state (00 §3). A stale worker's writes are rejected; it can never create a new provider operation.

## 7. Domain architecture (Baseline 2.0)

This section summarizes the rules; Baseline 2.0 §5–§13 is the full specification.

| Rule | Requirement |
| --- | --- |
| Domains | Ten: shared, organization, workflow, messaging, commerce, payments, retail, finance, notifications, support. Reporting and exports are read models, not a domain |
| One writer | Each authoritative record has one owning domain; no domain writes another's schema; no cross-schema foreign keys |
| Events | Written to the shared outbox in the same transaction as the change; delivered at least once; consumers deduplicate by event id and order by aggregate version (Baseline §10) |
| Approvals | Owned by workflow. An approval authorizes one exact command; the owning domain rechecks and executes it and emits its own event; approval never changes money state (Workflow 0.3 §6) |
| Collection gates | Payments checks eligibility, restrictions and limits when a request is created and again before each provider call, failing closed (Baseline §12.1) |
| Limit reservation | Capacity is reserved in the same transaction that creates the payment request, under a lock on the limit counters, and held until the payment reaches a final state |
| Time-based policy | Eligibility, restrictions, limits and settlement accounts are immutable start-dated series; scheduled rows can be cancelled before they start (Organization 0.4 §4.0) |
| Status vocabulary | Being reconciled between 00, 02 and Baseline 2.0 (N13); APIs expose 00's state names until decided |

Domain specifications: organization and workflow are drafted; the remaining domains are specified in 04.

### Architecture decision records to confirm

| ADR | Decision | Status |
| --- | --- | --- |
| ADR-001 | Rust backend | Decided |
| ADR-002 | Modular monolith, two process types | Proposed |
| ADR-003 | PostgreSQL as single source of truth; Postgres-backed job queue | Proposed |
| ADR-004 | Tokio + Axum + SQLx | Proposed |
| ADR-005 | Double-entry append-only ledger (04 §3) | Proposed |
| ADR-006 | Callback-as-hint, verify-by-query | Proposed |
| ADR-007 | Mobile client approach | Decided — native Android in Kotlin with Jetpack Compose (decided by Mwapsam 26 Dec 2026, replacing React Native with Expo); iOS client Open |
| ADR-008 | Hosting provider and region | Decided — Infratel Zambia, staging and production (Mwapsam, 28 Dec 2026; docs/adr/ADR-008); Infratel's written confirmation still owed as evidence |
| ADR-009 | Real-time media build vs buy | Open (before G4) |
| ADR-010 | Provider integration model: direct vs aggregator | Open (Phase 0) |
| ADR-011 | Card acquirer or processor and card-data scope | Open (before card sub-gate) |
| ADR-012 | Ten domains, one schema and producer role each, outbox between them (Baseline 2.0) | Accepted (Baseline 2.0 P1) |
| ADR-013 | PostgreSQL self-managed by Scanpay | Decided 21 Oct 2026 |
| ADR-014 | Approvals in a separate workflow domain with an execution contract | Proposed |
| ADR-015 | Cross-domain reads through owner-privilege contract views, forced row-level security | Proposed; depends on shared 0.7 (CR-7) |
| ADR-016 | Web framework for the business workspace and the operations console | Open |
| ADR-017 | Database role layout: owner, per-domain producer and contract roles, two login roles (docs/adr/ADR-017) | Accepted 17 Dec 2026 (Mwapsam); engineering-lead and security review still owed |

Each proposed or open ADR gets an owner, alternatives, decision criteria, consequences and a decision deadline in Phase 0. Provider-integration and ledger ADRs are decided on verified capability, accounting and failure behaviour, not coding convenience.

**Cross-references:** requirements 01 §3–4 · flows 02 · client constraints 03 §5 · schema 04 · delivery and tests 06.
