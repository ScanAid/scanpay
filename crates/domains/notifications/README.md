# notifications (chunk 9)

**Status:** Deferred; only what Phases 1–4 need (none planned). No tables yet.

**Specification:** 04 §8.6

**Owns:** Templates, notifications, deliveries, preferences, send requests.

**Blocking decisions:** DEC-36; SMS vendor.

## Rules

- `src/domain/` holds pure logic (types, state machines, policy); no I/O.
- `src/db/` reads and writes only the `notifications` schema, as this domain's producer role.
- Other domains are used only through their commands, outbox events and read-only contract views. No cross-schema foreign keys.
