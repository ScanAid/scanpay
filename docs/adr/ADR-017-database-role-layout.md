# ADR-017: Database role layout

- **Status:** Accepted, 17 Dec 2026, by Mwapsam (product owner), deciding directly. The engineering-lead and security review this ADR names is still to happen and may reopen an item
- **Owner:** Engineering lead, with security sign-off
- **Decision deadline or gate:** Before the first domain migration (the freeze gate was removed on 15 Dec 2026; 06 §2A). Every domain's grants and its implementation-acceptance tests depend on it, and so does the merchant pilot (V26: tenant-isolation tests with the real roles).
- **Date:** 22 Oct 2026

## Context

Two role layouts are on record, and they disagree:

- **00 §5** (governs) lists five shared roles:
  - `scanpay_owner` owns the schemas and runs migrations, and is never used by running services;
  - `scanpay_ledger` owns the ledger tables and the `SECURITY DEFINER` posting functions, and cannot log in;
  - `scanpay_app` and `scanpay_worker` are the service roles;
  - `scanpay_ops_read` is read-only.
- **ADR-012** (accepted) and **Baseline 2.0** give each of the ten domains its own schema and producer role.
- **Organization 0.4** assumes `organization_producer` owns schema `organization` and its tables, and `organization_contract` owns the contract views and functions. Shared 0.7 §2 is cited as the source but is still a draft.

The Organization 0.4 layout makes the runtime role the table owner. 00 §5 forbids that, and two PostgreSQL facts show why it matters:

1. **An owner can disable its own row-level security** (`ALTER TABLE … NO FORCE ROW LEVEL SECURITY` or `DISABLE ROW LEVEL SECURITY`). FORCE RLS only constrains an owner that chooses to leave it on.
2. **Revoking UPDATE and DELETE from an owner does not hold.** Organization 0.4 revokes them from `organization_producer` on append-only tables, but an owner can grant them back to itself.

Until this is decided, local development connects as the compose superuser. Row-level security does not apply to a superuser, so R8 and I9 cannot be tested at all (CLAUDE.md, Open decisions).

## Options

### A. Organization 0.4 as written: the producer owns its schema

- **Benefit:** fewest roles.
- **Cost:** conflicts with 00 §5.
- **Cost:** the running service can turn off RLS and re-grant itself revoked rights, so append-only and RLS guards depend on application code alone.

### B. Owner, producer and contract roles per domain, with two login roles

- **Owners:**
  - `scanpay_owner` (NOLOGIN) owns every domain schema and its tables, triggers and policies;
  - `scanpay_ledger` (NOLOGIN) owns the ledger tables and posting functions, as in 00 §5.
- **`<domain>_producer` (NOLOGIN, not an owner):**
  - can run SELECT, INSERT and UPDATE on its own schema, table by table;
  - gets no UPDATE or DELETE on append-only tables, and that revocation holds because it isn't the owner;
  - can SELECT the contract views it consumes;
  - `finance_producer` can EXECUTE the posting functions but cannot write ledger tables directly (00 §5).
- **`<domain>_contract` (NOLOGIN, not an owner, no BYPASSRLS):** owns that domain's contract views and functions, as already designed and spike-tested in Organization 0.4 §7.2 (spike Q2).
- **Login roles:**
  - `scanpay_app` and `scanpay_worker` are LOGIN, NOSUPERUSER, NOBYPASSRLS, NOCREATEROLE and NOCREATEDB. Each producer role is granted to them `WITH INHERIT FALSE, SET TRUE` (PostgreSQL 16+), so a login role alone has no table privileges.
  - Each command transaction begins with `SET LOCAL ROLE <domain>_producer`, then `SET LOCAL transaction_timeout` (Workflow 0.3; spike Q3), then `SET LOCAL app.organization_id` after authorization.
  - A write to another domain's schema then fails in the database (`42501`), not only in review.
- **`scanpay_migrator`:** LOGIN, a member of `scanpay_owner` and `scanpay_ledger`, used only by `apps/migrate`.
- **`scanpay_ops_read`:** unchanged from 00 §5.
- **Benefits:** matches 00 §5 and ADR-012, and enforces one writer per schema in the database.
- **Cost:** about 20 NOLOGIN roles, and every command must set its role first. Code that forgets gets no privileges, so the mistake fails closed.

### C. As B, but one owner role per domain

- **Benefit:** a migration can only touch its own domain's schema.
- **Cost:** ten more roles for a risk already covered by migration review (06 §2A gate 1), and the departure from 00 §5's single `scanpay_owner` is larger.

### D. One login role per domain, with a pool per domain

- **Benefit:** no `SET ROLE` is needed.
- **Cost:** up to 20 pools and 20 credentials for one modular monolith.

## Decision

**Accepted: option B** (17 Dec 2026). Before that it was proposed as follows. The questions B leaves open (PostgreSQL version, the authentication lookup for finding R-02, platform workers for R-03, the read role, role creation, credentials) are set out with recommendations in `docs/decisions/2026-12-17-ADR-017-DEC-31-options.md` §1.2. It is the only option that keeps 00 §5 (runtime roles never own tables), ADR-012 (one producer per domain) and the Organization 0.4 §7.2 contract design. It also turns one writer per schema and append-only tables from conventions into database errors.

Limit, stated plainly (05 §4, Workflow 0.3 §2.1): compromised backend code can run `SET ROLE` and change session settings. The role layout protects against application mistakes, not against compromised code.

**Settled with it (decision pack §1.2, all as recommended):**
- **A1:** PostgreSQL 17 minimum (`transaction_timeout`; `INHERIT FALSE, SET TRUE`).
- **A2 (finding R-02):** a NOLOGIN `shared_auth` role, with RLS policies `TO shared_auth` on the device, cashier-session and user-session tables. Authentication reaches them only through `SECURITY DEFINER` functions owned by `shared_auth`, with a fixed `search_path`, that look up by credential hash and return device or session id, organization id and status, nothing else. `scanpay_app` gets EXECUTE on those functions only.
- **A3 (finding R-03):** NOLOGIN `shared_dispatcher` and `shared_job_runner` roles, granted to `scanpay_worker` `WITH INHERIT FALSE, SET TRUE`, with RLS policies `TO` each role for SELECT across organizations and UPDATE granted on progress columns only (outbox: `published_at`, `attempts`, `last_error`; jobs: `state`, `attempts`, `lease_until`, `last_error`). Payload and envelope columns stay immutable.
- **A4:** reads use the domain's producer role inside a `READ ONLY` transaction; no reader roles in Phase 1.
- **A5:** roles are created outside migrations (below).
- **A6:** one login role and `DATABASE_URL` per binary.
- **A7:** `scanpay_ops_read` is created when the operations console needs it.

## Implementation status (17 Dec 2026)

- **Built:** `ops/postgres/bootstrap.sql` (roles, memberships, database grants), the compose init script, `docs/runbooks/database-roles.md`, and one migration per domain creating its schema owned by `scanpay_owner`.
- **Startup checks (built 17 Dec 2026):** the API and worker refuse a login role that owns, or is a member of a role that owns, any schema or table (`scanpay_db::check_runtime_role`; membership is direct or indirect, whatever its INHERIT and SET options). It runs once, at startup: it catches wrong credentials, and does not watch objects created later. The guarantee at runtime is the database's own privileges and the role layout, not this check. `DATABASE_ALLOW_PRIVILEGED_ROLE` is removed: a superuser or BYPASSRLS role is refused in every deployment, and a leftover setting is a configuration error.
- **Tested:** `crates/infra/db/tests/roles.rs`, 15 tests against PostgreSQL 17, in CI. They cover the role attributes, the memberships (`INHERIT FALSE, SET TRUE`), the migrator acting as owner, schema ownership and usage, the login roles reaching nothing alone, refused `SET ROLE` to owner and platform roles, the schema check passing as `scanpay_app` and `scanpay_worker`, the migration guard refusing a role that runs migrations as itself, the runtime roles passing the ownership check, the migrator refused as a runtime role (with and without its default role), a role two memberships from `scanpay_owner` refused even with `INHERIT FALSE, SET FALSE`, and a superuser refused at connect.
- **Limit of the migration guard:** it checks `current_user`, so a superuser who runs `SET ROLE scanpay_owner` first passes it. Nothing in the migrations can stop a superuser; the control is who holds superuser credentials. The security review should confirm this is acceptable.
- **First tables (17 Dec 2026, migration `20261217000010`):** the table tests are built in `crates/infra/db/tests/shared_tables.rs`: another schema refused, append-only refused, `ALTER TABLE` refused to every runtime role, the dispatcher across organizations on delivery columns only, and `organization_v1` filtered by organization. With them (owner, 17 Dec 2026): every producer has USAGE on `shared`, and each `<domain>_contract` role is granted to `scanpay_owner` `WITH INHERIT FALSE, SET TRUE` in `bootstrap.sql`, so a migration can hand a contract view to it. A3's dispatcher columns gain `dead_lettered_at`.
- **`shared_auth` functions (17 Dec 2026, migration `20261217000011`):** five definer lookup functions owned by `shared_auth`, with `search_path = pg_catalog`. `bootstrap.sql` grants `shared_auth` to `scanpay_owner` `WITH INHERIT FALSE, SET TRUE` so the migration can hand them over. **Refinement of A2, approved by Mwapsam 17 Dec 2026 with the migration's self-review:** EXECUTE goes to `shared_producer`, not `scanpay_app`, because calling a function in `shared` needs USAGE on it, and the login role alone reaches no schema. Tested in `crates/infra/db/tests/auth_tables.rs`.
- **Not yet:** `shared_job_runner`'s policies (with jobs).

## Consequences

- **Roles are created outside migrations.** `CREATE ROLE` is cluster-wide and needs CREATEROLE, which `scanpay_migrator` must not hold. Locally, the compose init script creates them. On servers, an operations runbook (`docs/runbooks/`) creates them. Migrations hold only grants and ownership within schemas.
- **Each binary gets its own `DATABASE_URL`:** `migrate` as `scanpay_migrator`, `api` as `scanpay_app` and `worker` as `scanpay_worker`. Local development stops using the superuser, and `DATABASE_ALLOW_PRIVILEGED_ROLE` is removed.
- **New startup check:** `scanpay-db` refuses a login role that owns any domain schema or table, in addition to its current superuser and BYPASSRLS check.
- **Gate 2 tests**, run as the real roles against real PostgreSQL, must show that:
  - each producer is refused a write to another schema (`42501`);
  - append-only UPDATE and DELETE are refused;
  - a login role with no `SET ROLE` can read nothing;
  - `ALTER TABLE` is refused to every runtime role;
  - contract views filter by organization, extending ORG-60 and ORG-61.
- **Documents to update together if accepted:**
  - 00 §5: add per-domain producer and contract roles, and `scanpay_migrator`;
  - 04 §1;
  - 05 §4 and the §7 ADR table;
  - Organization 0.4: the conventions paragraph, §7.2 and the append-only paragraph, since `organization_producer` no longer owns the schema;
  - Workflow 0.3 §2.1;
  - the shared-domain specification in 04 (shared 0.7 §2 is superseded);
  - CLAUDE.md, Open decisions;
  - `migrations/README.md`.
