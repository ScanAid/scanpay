# organization (chunk 2)

**Status:** Phase 1 (memberships, business profile, settings, branches). KYB, eligibility, limits and settlement accounts are Phase 5.

**Built (18 Dec 2026), test first:** migration `20261218000000` (self-review approved by Mwapsam 18 Dec 2026; merges once CI passes on the pull request): `org_access_heads`, `memberships`, append-only `membership_transitions`, the reference data `roles`, `permissions` and `role_permissions` (DEC-31's matrix, with the permission codes in 05 §2, Proposed), `command_keys`, and the contract view `member_permissions_v1` (owned by `organization_contract`; read by shared, workflow, payments, commerce, retail, finance and messaging). Roles are keyed by their text code, not a uuid (decided 18 Dec 2026; departs from Organization 0.4 §3.5). `db::activate_founding_membership` makes the founder of a new organization its active Owner from `organization.created` (CR-3), keyed by that event's id; `domain::OrganizationCreated` parses the event. Tests: `crates/infra/db/tests/organization_tables.rs`, `tests/founding_membership.rs` and the unit tests in `src/domain`.

`consumers::organization_created` (18 Dec 2026) is the consumer the worker registers for `organization.created` v1: it runs the founding command and deduplicates through its key; a malformed event is reported for dead-lettering.

**The team built (19 Dec 2026, test first; decided by Mwapsam: invite by phone, the invitee accepts):** migration `20261219000002` (`invitations`, self-review approved by Mwapsam 19 Dec 2026, merges once CI passes on the pull request); `domain::team` (roles, which permission manages which, which need a second Owner) and `db::team` with `invite_member`, `revoke_invitation`, `list_invitations`, `my_invitations`, `accept_invitation` (on `CommandTx::run_for_invitee`), `list_members`, `change_member_role` and `change_member_status` (suspend, reinstate, remove). Events: `membership.activated`, `membership.role_changed`, `membership.status_changed`. Tests: `crates/infra/db/tests/invitation_tables.rs`, `tests/team.rs` (6), the API's `team` module. Proposed: invitations last 7 days; an Owner or Finance invitation or role change is refused `approval_required` once the organization has a second member, until the second Owner's approval is built.

**TEAM-05 approval flow built (20 Dec 2026, test first; decided by Mwapsam 19 Dec 2026):** migration `20261219000009` (`team.approve` and `role_change_requests`, self-review approved by Mwapsam 20 Dec 2026); `domain::team::gate` (direct, sole Owner with step-up, or another Owner's approval); in `db::team`, `invite_member` and `change_member_role` consume the caller's step-up for a change to or from Owner or Finance and, with two or more active Owners, open a request (`role_change.requested`) instead; `apply_role_change` (system command keyed by workflow's `approval.decided`, run by `consumers::approval_decided`) rechecks and applies it or ends it `rejected` or `lapsed`; `withdraw_role_change` and `list_role_change_requests` (`team.manage`). Tests: `tests/role_change.rs` (6). Suspending or removing an Owner stays direct (not covered by the decision; flagged).

**Not built yet:** delegable grants (0.4 §3.6), `branch_scope` (not needed: U6, decided 23 Dec 2026, keeps roles organization-wide), departure by the member themself, and the second Owner's approval for Owner and Finance. For Organization 0.4's owner: ORG-04 says a suspended member's command is "refused as not found"; this repo uses `membership_inactive` (05 TX-5; decided 18 Dec 2026); delegable permission grants (0.4 §3.6, only `status.post`, deferred); `branch_scope` (U6).

**Specification:** Organization Draft 0.4 (Claude Docs)

**Owns:** Memberships and roles, invitations, KYB cases, collection eligibility, restrictions, limit definitions, settlement accounts.

**Open decisions and what they block (OPEN-CODE):** U6 blocks branch tables. DEC-31 is decided (17 Dec 2026: Owner, Manager, Finance, Cashier, Viewer), with `return.authorize` (Owner, Manager) and `refund.request` (Owner, Manager, Cashier) added for Phase 2 on 19 Dec 2026 (migration `20261219000005`), and `data.export` (Owner, Manager, Finance; POS-18) on 21 Dec 2026 (migration `20261221000001`, self-review approved by Mwapsam 21 Dec 2026), and `stock.manage` (Owner, Manager; POS-13) on 21 Dec 2026 (migration `20261221000003`, self-review approved by Mwapsam 23 Dec 2026); Organization 0.4 §3 still lists four roles and needs Manager added. Phase 5 only: DEC-34 (safe default off), 35, 23, 28–30; N1, N2, N5, N6, N7, N12; KYB evidence list.

## Rules

- `src/domain/` holds pure logic (types, state machines, policy); no I/O.
- `src/db/` reads and writes only the `organization` schema, as this domain's producer role.
- Other domains are used only through their commands, outbox events and read-only contract views. No cross-schema foreign keys.
