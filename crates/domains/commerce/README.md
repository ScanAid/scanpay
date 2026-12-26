# commerce (chunk 3)

**Status:** customer records built (V24, decided by Mwapsam 24 Dec 2026; migrations `20261224000005`–`0006`: self-reviews approved by Mwapsam 24 Dec 2026); invoices deferred. The product catalogue is retail's (V4a, decided by Mwapsam 18 Dec 2026).

**Specification:** 04 §8.2

**Owns:** Customers and contacts, products and prices, invoices, adjustments and allocations.

**Open decisions and what they block (OPEN-CODE):** V4b is decided (19 Dec 2026): stock is retail's, not commerce's. V24 is decided (24 Dec 2026): commerce owns customers, with a name, an optional phone and an optional note, an informed flag, erase on request and no marketing use; `/v1/customers` (Owner and Manager write, Cashier and Viewer read). **Built 25 Dec 2026:** retail names a customer on a sale and filters sales by customer, through `commerce.customer_v1` (id, name and status only). **Not built:** a customer on receipts and exports, a till-terminal read. The legal basis for holding the data is not settled and stays a pilot-entry item. Deferred invoicing: DEC-25, 26, 17; C4; N9.

## Rules

- `src/domain/` holds pure logic (types, state machines, policy); no I/O.
- `src/db/` reads and writes only the `commerce` schema, as this domain's producer role.
- Other domains are used only through their commands, outbox events and read-only contract views. No cross-schema foreign keys.
