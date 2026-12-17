# organization (chunk 2)

**Status:** Phase 1 (business profile, settings, branches). No tables yet. KYB, eligibility, limits and settlement accounts are Phase 5.

**Specification:** Organization Draft 0.4 (Claude Docs)

**Owns:** Memberships and roles, invitations, KYB cases, collection eligibility, restrictions, limit definitions, settlement accounts.

**Open decisions and what they block (OPEN-CODE):** U6 blocks branch tables. DEC-31 is decided (17 Dec 2026: Owner, Manager, Finance, Cashier, Viewer); Organization 0.4 §3 still lists four roles and needs Manager added. Phase 5 only: DEC-34 (safe default off), 35, 23, 28–30; N1, N2, N5, N6, N7, N12; KYB evidence list.

## Rules

- `src/domain/` holds pure logic (types, state machines, policy); no I/O.
- `src/db/` reads and writes only the `organization` schema, as this domain's producer role.
- Other domains are used only through their commands, outbox events and read-only contract views. No cross-schema foreign keys.
