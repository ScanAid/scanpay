# Solo-migration register

Every migration merged under the temporary solo-development rule (06 §2A condition 8; Mwapsam, 17 Dec 2026) is listed here, with its self-review.

**Before G1**, an independent PostgreSQL and security reviewer reviews every migration on this list and ADR-017 (a G1 exit criterion). Each finding is resolved and verified before any real merchant is onboarded. The rule, and this register, end at G1 at the latest. Once a second engineer joins, new migrations go back to the two-person rule and aren't added here.

## Migrations

| Migration | What it does | Self-review | Approved by Mwapsam | Merged | Independent review |
| --- | --- | --- | --- | --- | --- |
| `20261217000000` | Creates the empty `shared` schema, owned by `scanpay_owner`; USAGE for shared's own roles only | [Approved](migration-self-review.md#20261217000000020261217000009-one-empty-schema-per-domain) (item 10 on the PR) | 17 Dec 2026 | No | Pending (due before G1) |
| `20261217000001` | Creates the empty `organization` schema, owned by `scanpay_owner`; USAGE for organization's own roles only | [Approved](migration-self-review.md#20261217000000020261217000009-one-empty-schema-per-domain) (item 10 on the PR) | 17 Dec 2026 | No | Pending (due before G1) |
| `20261217000002` | Creates the empty `workflow` schema, owned by `scanpay_owner`; USAGE for workflow's own roles only | [Approved](migration-self-review.md#20261217000000020261217000009-one-empty-schema-per-domain) (item 10 on the PR) | 17 Dec 2026 | No | Pending (due before G1) |
| `20261217000003` | Creates the empty `messaging` schema, owned by `scanpay_owner`; USAGE for messaging's own roles only | [Approved](migration-self-review.md#20261217000000020261217000009-one-empty-schema-per-domain) (item 10 on the PR) | 17 Dec 2026 | No | Pending (due before G1) |
| `20261217000004` | Creates the empty `commerce` schema, owned by `scanpay_owner`; USAGE for commerce's own roles only | [Approved](migration-self-review.md#20261217000000020261217000009-one-empty-schema-per-domain) (item 10 on the PR) | 17 Dec 2026 | No | Pending (due before G1) |
| `20261217000005` | Creates the empty `payments` schema, owned by `scanpay_owner`; USAGE for payments's own roles only | [Approved](migration-self-review.md#20261217000000020261217000009-one-empty-schema-per-domain) (item 10 on the PR) | 17 Dec 2026 | No | Pending (due before G1) |
| `20261217000006` | Creates the empty `retail` schema, owned by `scanpay_owner`; USAGE for retail's own roles only | [Approved](migration-self-review.md#20261217000000020261217000009-one-empty-schema-per-domain) (item 10 on the PR) | 17 Dec 2026 | No | Pending (due before G1) |
| `20261217000007` | Creates the empty `finance` schema, owned by `scanpay_owner`; USAGE for finance's own roles only | [Approved](migration-self-review.md#20261217000000020261217000009-one-empty-schema-per-domain) (item 10 on the PR) | 17 Dec 2026 | No | Pending (due before G1) |
| `20261217000008` | Creates the empty `notifications` schema, owned by `scanpay_owner`; USAGE for notifications's own roles only | [Approved](migration-self-review.md#20261217000000020261217000009-one-empty-schema-per-domain) (item 10 on the PR) | 17 Dec 2026 | No | Pending (due before G1) |
| `20261217000009` | Creates the empty `support` schema, owned by `scanpay_owner`; USAGE for support's own roles only | [Approved](migration-self-review.md#20261217000000020261217000009-one-empty-schema-per-domain) (item 10 on the PR) | 17 Dec 2026 | No | Pending (due before G1) |

| `20261217000010` | shared: `organizations` (forward-only status trigger), append-only `audit_records` and `outbox_events` (INSERT only per producer and organization; dispatcher updates delivery columns), `organization_v1` owned by `shared_contract`; every producer gets USAGE on `shared`. Comes with a role-script change (contract roles granted to `scanpay_owner`, SET only) | [Approved](migration-self-review.md#20261217000010-shared-organizations-audit-records-outbox-and-organization_v1) (item 10 on the PR) | 17 Dec 2026 | No | Pending (due before G1) |

| `20261217000011` | shared: `users`, `user_identifiers`, `user_credentials` (no PIN), `user_sessions` (opaque access token and rotating refresh token, hashes only), `otp_challenges`; RLS keyed to the user; five `shared_auth` definer lookup functions, EXECUTE for `shared_producer` only. Comes with a role-script change (`shared_auth` granted to `scanpay_owner`, SET only) | [Approved](migration-self-review.md#20261217000011-shared-users-identifiers-credentials-sessions-and-otp-challenges) (item 10 on the PR) | 17 Dec 2026 | No | Pending (due before G1) |

| `20261217000012` | shared: `command_keys`, one table with two scopes (organization keys; user keys for `create_organization`); RLS by scope; outcome set once and required at commit; `shared_producer` only, no DELETE | [Approved](migration-self-review.md#20261217000012-shared-command-keys) (item 10 on the PR) | 17 Dec 2026 | No | Pending (due before G1) |

| `20261217000013` | shared: every policy (organizations, the 20 producer insert policies on audit and outbox, `own_user` on the four user tables) and `organization_v1` read the context through `nullif(…, '')`, so a reset context matches nothing instead of raising `22P02`. No grant or access rule changes | [Approved](migration-self-review.md#20261217000013-shared-policies-and-organization_v1-read-the-context-through-nullif) (item 10 on the PR) | 17 Dec 2026 | No | Pending (due before G1) |
| `20261217000014` | shared: `request_otp` replaces `issue_otp`, adding per-phone limits (one code per 60 s, five per hour; Proposed) under an advisory lock, plus an index on `(identifier_hash, created_at)`. EXECUTE to `shared_producer` only, as before | [Approved](migration-self-review.md#20261217000014-otp-limits-per-phone-request_otp-replaces-issue_otp) (item 10 on the PR) | 17 Dec 2026 | No | Pending (due before G1) |
| `20261218000000` | organization: `org_access_heads`, `memberships` (status per 0.4 §5.2; history row and an active Owner required at commit), append-only `membership_transitions`, reference `roles`, `permissions` and `role_permissions` (DEC-31's matrix), `command_keys` (system commands keyed by event id), and `member_permissions_v1` owned by `organization_contract`; seven producers get USAGE on `organization` and SELECT on the view | [Approved](migration-self-review.md#20261218000000-organization-memberships-transitions-roles-and-permissions-command-keys-and-member_permissions_v1) (item 10 on the PR) | 18 Dec 2026 | No | Pending (due before G1) |
| `20261218000001` | shared: `outbox_events.next_attempt_at` (when a failed event may be tried again; NULL means due), UPDATE for `shared_dispatcher` only; the pending index becomes `outbox_events_undelivered`, plus an index by aggregate for ordered delivery | [Approved](migration-self-review.md#20261218000001-outbox-next_attempt_at) (item 10 on the PR) | 18 Dec 2026 | No | Pending (due before G1) |
| `20261218000002` | organization: SELECT on `member_permissions_v1` for `organization_producer`, so organization's own member commands authorize through the view like every other domain (`CommandTx::run_member`) | [Approved](migration-self-review.md#20261218000002-organizations-own-producer-reads-member_permissions_v1) (item 10 on the PR) | 18 Dec 2026 | No | Pending (due before G1) |
| `20261218000003` | retail: `command_keys` and `tills` (Phase 1 slice 1; V4a decided, U6 safe default) | [Approved](migration-self-review.md#20261218000003-retails-command-keys-and-tills) (item 10 on the PR) | 18 Dec 2026 | No | Pending (due before G1) |
| `20261218000004` | retail: `till_v1` contract view, read by shared to check a till (Phase 1 slice 2) | [Awaiting approval](migration-self-review.md#20261218000004-retails-till_v1-contract-view) | — | No | Pending (due before G1) |
| `20261218000005` | shared: `devices`, `device_enrollment_codes`, `device_enrollment_failures` and `shared.enroll_device` (Phase 1 slice 2; R-06) | [Awaiting approval](migration-self-review.md#20261218000005-shareds-device-enrollment) | — | No | Pending (due before G1) |

## Also in scope for the independent review

- **ADR-017** and `ops/postgres/bootstrap.sql`: the roles, memberships and database grants.
- **The superuser limit:** the migration guard can't stop a superuser who runs `SET ROLE scanpay_owner` first, so the control is who holds superuser credentials. The reviewer should confirm this residual risk is acceptable.

## Independent review findings

None yet. No reviewer has been engaged.
