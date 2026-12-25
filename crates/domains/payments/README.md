# payments (chunk 6)

**Status:** Phase 5 (provider integrations). From Phase 2, only `payment_transactions` with origin `recorded_external` once V25 is decided. No tables yet.

**Specification:** 04 §3 and §8.1

**Owns:** Payment intents, provider attempts, evidence, escalations, refunds, provider reversals, receipts, QR codes, limit reservations.

**Open decisions and what they block (OPEN-CODE):** V25 is decided (23 Dec 2026: recorded and split tenders, labelled recorded by cashier, never verified); nothing is built yet, and where the tender tables live is settled when its slice is designed. Phase 5 only: SM, DEC-18, V6–V16, V18, V19 (`docs/findings/2026-12-15-payment-settlement-design-notes.md`); C1, C2, C5, C6, N13; DEC-27, 34, 35; N4, N8, N10, N11.

## Rules

- `src/domain/` holds pure logic (types, state machines, policy); no I/O.
- `src/db/` reads and writes only the `payments` schema, as this domain's producer role.
- Other domains are used only through their commands, outbox events and read-only contract views. No cross-schema foreign keys.
