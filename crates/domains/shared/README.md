# shared (chunk 1)

**Status:** Phase 1 (foundation: users, credentials, devices, sessions, organizations, audit, outbox). Tables and the first command built (17 Dec 2026). The outbox dispatcher (`db::outbox::dispatch_one`, with the retry policy in `domain::outbox`) built 18 Dec 2026: the worker delivers each due event to its consumers, then publishes, retries with backoff (Proposed: 1 s doubling, 10 attempts) or dead-letters it (04 §8.0.6). Tests: `tests/outbox_dispatch.rs`.

**Specification:** 04 §8.0, Draft 0.1 (17 Dec 2026), Proposed and not reviewed (Phase 1 entry condition 5, 06 §2A); Shared draft 0.7 was superseded by the repo specs on 17 Dec 2026.

**Owns:** Users, credentials, devices, sessions, organizations, documents, audit log, outbox and jobs.

**Open decisions and what they block (OPEN-CODE):** the shared-domain specification in 04 §8.0 (Draft 0.1; must meet CR-1 to CR-11) has Mwapsam's owner review (17 Dec 2026, not independent), so its tables may be built; findings R-04 to R-11 are decided (`docs/decisions/2026-12-17-R-04-R-11-options.md`), and the independent review is a G1 exit criterion; ADR-018 blocks devices and cashier sessions; ADR-019 blocks audit and outbox grants; ADR-017 and DEC-31 are decided (17 Dec 2026): authentication lookups go through `shared_auth` functions, the worker runs as `shared_dispatcher` and `shared_job_runner`, and permissions are in 05 §2; device registration and credentials follow the sale-id trust policy (04 §8.4).

**Tables built (17 Dec 2026, migration `20261217000010`; self-review approved 17 Dec 2026, merges once CI passes):** `organizations`, `audit_records`, `outbox_events` and the `organization_v1` view; tested in `crates/infra/db/tests/shared_tables.rs`. Then (migration `20261217000011`; self-review approved 17 Dec 2026, merges once CI passes): `users`, `user_identifiers`, `user_credentials`, `user_sessions`, `otp_challenges` and the `shared_auth` lookup functions; tested in `auth_tables.rs`. Then (migration `20261217000012`; self-review approved 17 Dec 2026, merges once CI passes): `command_keys`, one table with two scopes (organization keys, and keys of the signed-in user for `create_organization`); tested in `command_keys.rs`. Then (migration `20261217000013`; self-review approved 17 Dec 2026, merges once CI passes): every policy and `organization_v1` read the context through `nullif(…, '')`, so a reset context matches nothing instead of raising; tested in `context_reset.rs`.

**Commands built (17 Dec 2026, test first):** `create_organization` (`db::create_organization`, request rules in `domain::NewOrganization`): any signed-in user, refused `user_held` while held; the organization starts `active`; `organization.created` names the founder (`shr_21`); tests in `tests/create_organization.rs`. The founder's Owner membership is organization's to write when it consumes that event, so a new organization can't yet be selected. Its HTTP endpoint, `POST /v1/organizations`, is in `apps/api/src/organizations.rs` (18 Dec 2026).

**Sign-in built (17 Dec 2026, test first; values Proposed in 05 §4):** `db::auth::request_otp` (per-phone limits in `shared.request_otp`, migration `20261217000014`, self-review approved 17 Dec 2026, merges once CI passes), `db::auth::verify_otp_and_enroll` (code, ECDSA P-256 device key proven by signing the challenge, user created on first sign-in, session issued) and `db::auth::refresh_session` (rotation; reuse revokes the family). Pure parts in `domain::auth`: `AuthKey`, `OtpCode`, `DeviceKey`, token generation. Tests in `tests/sign_in.rs`; the HTTP endpoints are in `apps/api/src/sign_in.rs`. Not built yet: challenge sign-in on a registered device, logout, the new-device notification.

## Rules

- `src/domain/` holds pure logic (types, state machines, policy); no I/O.
- `src/db/` reads and writes only the `shared` schema, as this domain's producer role.
- Other domains are used only through their commands, outbox events and read-only contract views. No cross-schema foreign keys.
