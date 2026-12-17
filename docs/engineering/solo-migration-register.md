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

## Also in scope for the independent review

- **ADR-017** and `ops/postgres/bootstrap.sql`: the roles, memberships and database grants.
- **The superuser limit:** the migration guard can't stop a superuser who runs `SET ROLE scanpay_owner` first, so the control is who holds superuser credentials. The reviewer should confirm this residual risk is acceptable.

## Independent review findings

None yet. No reviewer has been engaged.
