# commerce (chunk 3)

**Status:** customers later (V24); invoices deferred. The product catalogue is retail's (V4a, decided by Mwapsam 18 Dec 2026). No tables yet.

**Specification:** 04 §8.2

**Owns:** Customers and contacts, products and prices, invoices, adjustments and allocations.

**Open decisions and what they block (OPEN-CODE):** V4b is decided (19 Dec 2026): stock is retail's, not commerce's. V24 blocks customer records (walk-in sales only until then). Deferred invoicing: DEC-25, 26, 17; C4; N9.

## Rules

- `src/domain/` holds pure logic (types, state machines, policy); no I/O.
- `src/db/` reads and writes only the `commerce` schema, as this domain's producer role.
- Other domains are used only through their commands, outbox events and read-only contract views. No cross-schema foreign keys.
