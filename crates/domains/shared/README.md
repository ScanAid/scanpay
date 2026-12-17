# shared (chunk 1)

**Status:** Phase 1 (foundation: users, credentials, devices, sessions, organizations, audit, outbox). No tables yet.

**Specification:** 04 §8.0, Draft 0.1 (17 Dec 2026), Proposed and not reviewed (Phase 1 entry condition 5, 06 §2A); Shared draft 0.7 was superseded by the repo specs on 17 Dec 2026.

**Owns:** Users, credentials, devices, sessions, organizations, documents, audit log, outbox and jobs.

**Open decisions and what they block (OPEN-CODE):** the shared-domain specification in 04 §8.0 (Draft 0.1; must meet CR-1 to CR-11) has Mwapsam's owner review (17 Dec 2026, not independent), so its tables may be built; findings R-04 to R-11 are decided (`docs/decisions/2026-12-17-R-04-R-11-options.md`), and the independent review is a G1 exit criterion; ADR-018 blocks devices and cashier sessions; ADR-019 blocks audit and outbox grants; ADR-017 and DEC-31 are decided (17 Dec 2026): authentication lookups go through `shared_auth` functions, the worker runs as `shared_dispatcher` and `shared_job_runner`, and permissions are in 05 §2; device registration and credentials follow the sale-id trust policy (04 §8.4).

**Tables built (17 Dec 2026, migration `20261217000010`; self-review approved 17 Dec 2026, merges once CI passes):** `organizations`, `audit_records`, `outbox_events` and the `organization_v1` view; tested in `crates/infra/db/tests/shared_tables.rs`. Then (migration `20261217000011`; self-review approved 17 Dec 2026, merges once CI passes): `users`, `user_identifiers`, `user_credentials`, `user_sessions`, `otp_challenges` and the `shared_auth` lookup functions; tested in `auth_tables.rs`. No Rust code uses them yet.

## Rules

- `src/domain/` holds pure logic (types, state machines, policy); no I/O.
- `src/db/` reads and writes only the `shared` schema, as this domain's producer role.
- Other domains are used only through their commands, outbox events and read-only contract views. No cross-schema foreign keys.
