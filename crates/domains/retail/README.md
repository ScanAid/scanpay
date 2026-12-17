# retail (chunk 5)

**Status:** Phase 1 core (tills, sessions, sales, cash allocations, voids, receipts, reprints); returns, cash refunds and cash-up in Phase 2. No tables yet.

**Specification:** 04 §8.4

**Owns:** Tills, till sessions, sales, tenders, returns.

**Open decisions and what they block (OPEN-CODE; safe default in brackets):** V4a product tables [read the catalogue through a contract view]; V20 void code [void only before tender, reason required]; V29 sale completion [04 §8.4 defaults]; V23 tax lines [no tax breakdown]; V25 recorded non-cash tenders [cash only]; V28 receipt numbering, before Phase 3 [server-issued, organization-unique]; V17 offline sync, Phase 3 [online only]; DEC-37 cash-up and refunds [no rounding, supervisor approval]; U6 branch reference [nullable]; V3, V5 Phase 4.

**Never depends on** `scanpay-payments` or `crates/infra/*` (04 §8.4 dependency boundary).

## Rules

- `src/domain/` holds pure logic (types, state machines, policy); no I/O.
- `src/db/` reads and writes only the `retail` schema, as this domain's producer role.
- Other domains are used only through their commands, outbox events and read-only contract views. No cross-schema foreign keys.
