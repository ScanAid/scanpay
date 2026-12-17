# commerce (chunk 3)

**Status:** Phase 1 for the product catalogue if V4a places it here; customers later (V24); invoices deferred. No tables yet.

**Specification:** 04 §8.2

**Owns:** Customers and contacts, products and prices, invoices, adjustments and allocations.

**Open decisions and what they block (OPEN-CODE):** V4a blocks the product tables (minimum product contract in 04 §8.4); V4b blocks stock (Phase 2); V24 blocks customer records (walk-in sales only until then). Deferred invoicing: DEC-25, 26, 17; C4; N9.

## Rules

- `src/domain/` holds pure logic (types, state machines, policy); no I/O.
- `src/db/` reads and writes only the `commerce` schema, as this domain's producer role.
- Other domains are used only through their commands, outbox events and read-only contract views. No cross-schema foreign keys.
