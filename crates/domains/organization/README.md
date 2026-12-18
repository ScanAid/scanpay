# organization (chunk 2)

**Status:** Phase 1 (memberships, business profile, settings, branches). KYB, eligibility, limits and settlement accounts are Phase 5.

**Built (18 Dec 2026), test first:** migration `20261218000000` (self-review approved by Mwapsam 18 Dec 2026; merges once CI passes on the pull request): `org_access_heads`, `memberships`, append-only `membership_transitions`, the reference data `roles`, `permissions` and `role_permissions` (DEC-31's matrix, with the permission codes in 05 §2, Proposed), `command_keys`, and the contract view `member_permissions_v1` (owned by `organization_contract`; read by shared, workflow, payments, commerce, retail, finance and messaging). Roles are keyed by their text code, not a uuid (decided 18 Dec 2026; departs from Organization 0.4 §3.5). `db::activate_founding_membership` makes the founder of a new organization its active Owner from `organization.created` (CR-3), keyed by that event's id; `domain::OrganizationCreated` parses the event. Tests: `crates/infra/db/tests/organization_tables.rs`, `tests/founding_membership.rs` and the unit tests in `src/domain`.

`consumers::organization_created` (18 Dec 2026) is the consumer the worker registers for `organization.created` v1: it runs the founding command and deduplicates through its key; a malformed event is reported for dead-lettering.

**Not built yet:** invitations (wait for the CR-4 phone lookup); member commands (suspend, reactivate, revoke, change role, depart), which will run on `CommandTx::run_member` (authorization built 18 Dec 2026; `organization_producer` reads `member_permissions_v1` from migration `20261218000002`, self-review approved by Mwapsam 18 Dec 2026). For Organization 0.4's owner: ORG-04 says a suspended member's command is "refused as not found"; this repo uses `membership_inactive` (05 TX-5; decided 18 Dec 2026); delegable permission grants (0.4 §3.6, only `status.post`, deferred); `branch_scope` (U6).

**Specification:** Organization Draft 0.4 (Claude Docs)

**Owns:** Memberships and roles, invitations, KYB cases, collection eligibility, restrictions, limit definitions, settlement accounts.

**Open decisions and what they block (OPEN-CODE):** U6 blocks branch tables. DEC-31 is decided (17 Dec 2026: Owner, Manager, Finance, Cashier, Viewer); Organization 0.4 §3 still lists four roles and needs Manager added. Phase 5 only: DEC-34 (safe default off), 35, 23, 28–30; N1, N2, N5, N6, N7, N12; KYB evidence list.

## Rules

- `src/domain/` holds pure logic (types, state machines, policy); no I/O.
- `src/db/` reads and writes only the `organization` schema, as this domain's producer role.
- Other domains are used only through their commands, outbox events and read-only contract views. No cross-schema foreign keys.
