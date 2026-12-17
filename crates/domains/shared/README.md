# shared (chunk 1)

**Status:** Phase 1 (foundation: users, credentials, devices, sessions, organizations, audit, outbox). No tables yet.

**Specification:** not written yet. To be specified in 04; Shared draft 0.7 was superseded by the repo specs on 17 Dec 2026.

**Owns:** Users, credentials, devices, sessions, organizations, documents, audit log, outbox and jobs.

**Open decisions and what they block (OPEN-CODE):** the shared-domain specification in 04 (not written; must meet CR-1 to CR-11) blocks every shared table; ADR-017 (role layout) blocks the first migration; DEC-31 blocks permissions; device registration and credentials follow the sale-id trust policy (04 §8.4).

## Rules

- `src/domain/` holds pure logic (types, state machines, policy); no I/O.
- `src/db/` reads and writes only the `shared` schema, as this domain's producer role.
- Other domains are used only through their commands, outbox events and read-only contract views. No cross-schema foreign keys.
