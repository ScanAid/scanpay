# finance (chunk 7)

**Status:** Phase 5. Before then, operational reports come from read models, not the ledger (V27, safe default: no posting). No tables yet.

**Specification:** 04 §3 and §8.3

**Owns:** Ledger (accounts, journal entries, postings, balances), statement imports, matching, reconciliation cases.

**Open decisions and what they block (OPEN-CODE):** V27 ledger scope before Phase 5; DEC-01, 18, 17; C3; V11, V14, V15 (Phase 5).

## Rules

- `src/domain/` holds pure logic (types, state machines, policy); no I/O.
- `src/db/` reads and writes only the `finance` schema, as this domain's producer role.
- Other domains are used only through their commands, outbox events and read-only contract views. No cross-schema foreign keys.
