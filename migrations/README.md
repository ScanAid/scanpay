# Migrations

One migration stream for the whole database, run only by `apps/migrate`.

**First migrations (17 Dec 2026, not yet merged; under the solo-development rule; self-review approved by Mwapsam 17 Dec 2026; CI on the pull request still to pass):** `20261217000000`–`…09`, one per domain, each creating that domain's empty schema, owned by `scanpay_owner` and usable only by the domain's own roles (ADR-017). Each refuses to run unless the session's current role is `scanpay_owner`, which is what `migrate` connected as `scanpay_migrator` gets (`docs/runbooks/database-roles.md`). The guard checks `current_user`. It refuses any role, a superuser included, that runs the migrations as itself. It does **not** stop a superuser who first runs `SET ROLE scanpay_owner`, because a superuser can become any role; that case is controlled by who holds superuser credentials (this runbook, servers section), not by the migrations. Tested by `adr017_migrations_refuse_to_run_as_any_role_but_scanpay_owner`. No tables yet. There is no freeze gate (removed 15 Dec 2026); instead rule OPEN-CODE applies (06 §2A): a table whose shape depends on an Open decision waits for that decision, and the domain README lists which. Approval of the 17 Dec 2026 documentation rewrite does not by itself start any migration work.

**Forward-only or resettable before production is Open (V21).** Recommended: until G5, dev and staging databases are disposable and the stream may be squashed or rewritten with review under condition 8; strictly forward-only from G5. Until V21 is decided, the stream is strictly forward-only.

## Rules

- File name: `<timestamp>_<domain>_<description>.sql`, for example `20261101120000_payments_intents.sql`.
- Each file touches one domain's schema only. No cross-schema foreign keys.
- **Migrations never create roles** (ADR-017, accepted 17 Dec 2026, A5). `CREATE ROLE` is cluster-wide and needs CREATEROLE, which `scanpay_migrator` doesn't hold. Roles are created by the compose init script locally and by a runbook on servers. Migrations hold only schemas, tables, policies, grants and ownership within schemas, as ADR-017 option B lays out.
- **Run `migrate` as `scanpay_migrator`, the API as `scanpay_app` and the worker as `scanpay_worker`** (ADR-017 A6; `docs/runbooks/database-roles.md`). The binaries refuse a superuser or BYPASSRLS role in every deployment, and the API and worker also refuse a role that owns, or can act as an owner of, a schema or table.
- `scanpay-db`'s `build.rs` makes a new migration rebuild the binaries that embed it.
- Forward-only (until V21 says otherwise): never edit a migration once merged; correct it with a new one.
- **Review (06 §2A, condition 8).** While Scanpay has one engineer (the solo-development rule, expiring at G1 at the latest): Mwapsam's explicit approval, a completed [self-review checklist](../docs/engineering/migration-self-review.md), green CI including the real-role PostgreSQL tests, and an entry in the [solo-migration register](../docs/engineering/solo-migration-register.md). CI fails if a migration file is missing from the register. Everything in the register gets an independent PostgreSQL and security review before G1. Once a second engineer joins, every new migration needs their approving review instead. Every migration runs against real PostgreSQL in CI. `apps/migrate` applies only migrations from a build of reviewed `main`.
- Ledger tables and posting functions wait for finance sign-off on the accounting model (00 §5) and for Phase 5 (V27).
- Each migration lands with the failing test that required it (TDD): schema tests and RLS tests against real PostgreSQL with the real roles.
