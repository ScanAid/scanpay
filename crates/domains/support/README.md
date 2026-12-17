# support (chunk 9)

**Status:** Deferred. No tables yet.

**Specification:** 04 §8.6

**Owns:** Support cases, disputes, case links and events, moderation items.

**Blocking decisions:** DEC-36.

## Rules

- `src/domain/` holds pure logic (types, state machines, policy); no I/O.
- `src/db/` reads and writes only the `support` schema, as this domain's producer role.
- Other domains are used only through their commands, outbox events and read-only contract views. No cross-schema foreign keys.
