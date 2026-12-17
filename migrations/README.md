# Migrations

One migration stream for the whole database, run only by `apps/migrate`.

**No migrations yet.** There is no freeze gate (removed 15 Dec 2026); instead rule OPEN-CODE applies (06 §2A): a table whose shape depends on an Open decision waits for that decision, and the domain README lists which. Approval of the 17 Dec 2026 documentation rewrite does not by itself start any migration work.

**Forward-only or resettable before production is Open (V21).** Recommended: until G5, dev and staging databases are disposable and the stream may be squashed or rewritten with second-engineer review; strictly forward-only from G5. Until V21 is decided, the stream is strictly forward-only.

## Rules

- File name: `<timestamp>_<domain>_<description>.sql`, for example `20261101120000_payments_intents.sql`.
- Each file touches one domain's schema only. No cross-schema foreign keys.
- The first migration creates the service roles and grants. Which roles is **Open**: 00 §5 lists five (`scanpay_owner`, `scanpay_ledger`, `scanpay_app`, `scanpay_worker`, `scanpay_ops_read`), while Baseline 2.0 and Organization 0.4 assume `<domain>_producer` / `<domain>_contract` roles from Shared 0.7 §2. Settle it (ADR-017) before writing that migration.
- `apps/api` refuses to start as a superuser or BYPASSRLS role unless `DATABASE_ALLOW_PRIVILEGED_ROLE=true`, which is accepted only with `SCANPAY_ENV=local` (the compose superuser). Once the service roles exist, local development should connect as them too and that setting can go.
- Forward-only (until V21 says otherwise): never edit a migration once merged; correct it with a new one.
- Every migration merges only with an approving review from an engineer other than its author (branch protection and a code-owner rule for this folder; 06 §2A, condition 8), and runs against real PostgreSQL in CI. `apps/migrate` applies only migrations from a build of reviewed `main`.
- Ledger tables and posting functions wait for finance sign-off on the accounting model (00 §5) and for Phase 5 (V27).
- Each migration lands with the failing test that required it (TDD): schema tests and RLS tests against real PostgreSQL with the real roles.
