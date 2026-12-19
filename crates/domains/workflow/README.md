# workflow (chunk 4)

**Status:** Phase 2 minimum (supervisor approvals for refunds and cash-up variances, R7). No tables yet.

**Specification:** Workflow Draft 0.3 (Claude Docs)

**Owns:** Approval requests, decisions and their execution contract.

**Open decisions and what they block (OPEN-CODE):** DEC-37 (approvers are Owner and Manager, never one's own request, per DEC-31, decided 17 Dec 2026; approval thresholds; safe default: approval for every refund and variance); DEC-23, 29/30; N1, N3.

## Rules

- `src/domain/` holds pure logic (types, state machines, policy); no I/O.
- `src/db/` reads and writes only the `workflow` schema, as this domain's producer role.
- Other domains are used only through their commands, outbox events and read-only contract views. No cross-schema foreign keys.
