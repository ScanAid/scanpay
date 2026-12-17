# messaging (chunk 8)

**Status:** Deferred (after Phase 5). No tables yet.

**Specification:** 04 §8.5

**Owns:** Threads, participants, assignments, messages, record cards, status posts, blocks.

**Blocking decisions:** DEC-32, 36.

## Rules

- `src/domain/` holds pure logic (types, state machines, policy); no I/O.
- `src/db/` reads and writes only the `messaging` schema, as this domain's producer role.
- Other domains are used only through their commands, outbox events and read-only contract views. No cross-schema foreign keys.
