# Migration self-review checklist (solo-development rule)

Used under the temporary solo-development rule for migrations (06 §2A condition 8, decided 17 Dec 2026). The rule expires at G1 at the latest. While Scanpay has one engineer, a migration merges only when:

- this checklist is completed for it, in the pull request description or under "Self-reviews" below;
- Mwapsam approves it explicitly;
- CI is green;
- it is entered in the [solo-migration register](solo-migration-register.md).

**This checklist is engineering approval, not independent assurance.** Every migration merged under it is reviewed independently before G1.

## Checklist

Answer each item with evidence: a test name, a CI run, or "not applicable" with a reason.

| # | Check |
| --- | --- |
| 1 | **One domain.** The file name is `<timestamp>_<domain>_<description>.sql` and it touches that domain's schema only. There are no cross-schema foreign keys |
| 2 | **Runs as owner.** It refuses to run unless `current_user` is `scanpay_owner`, and every object it creates is owned by `scanpay_owner` (or `scanpay_ledger` for ledger objects) |
| 3 | **ADR-017 only.** It creates no role, and grants nothing outside the ADR-017 layout: the producer writes its own schema; the contract role owns its views; the `shared_*` roles get only what A2 and A3 give them. It grants no SUPERUSER, BYPASSRLS, CREATEROLE or CREATEDB |
| 4 | **RLS.** Every new tenant table has `organization_id`, ENABLE and FORCE ROW LEVEL SECURITY, and a policy keyed to `current_setting('app.organization_id', true)`. Or: not applicable (no table) |
| 5 | **Append-only.** Append-only tables grant no UPDATE or DELETE to any runtime role. Or: not applicable |
| 6 | **Tests first.** The failing test that demanded the migration came first. It runs against PostgreSQL 17 under the real restricted roles and covers what the migration touches: ownership, grants, RLS and a cross-organization denial |
| 7 | **Open decisions.** Nothing in it depends on an Open decision (OPEN-CODE), or it builds only the documented safe default |
| 8 | **Forward-only.** It doesn't edit a merged migration (V21 Open: forward-only) |
| 9 | **Docs in step.** 04 (and 05 where relevant) describes what it creates |
| 10 | **CI green.** `fmt, clippy, test` (including `crates/infra/db/tests`), `security: dependencies` and `security: secrets` all passed on the pull request |

## Self-reviews

### `20261217000000`–`20261217000009`: one empty schema per domain

- **Status:** drafted by Claude on 17 Dec 2026 from the evidence below. **Approved by Mwapsam, 17 Dec 2026** (engineering approval under the solo-development rule; not independent assurance). Item 10 is still to be completed on the pull request: they don't merge until CI is green there.

| # | Evidence |
| --- | --- |
| 1 | Ten files, one per domain (`…_<domain>_schema.sql`), each creating only its own schema. No tables, so no foreign keys |
| 2 | Each opens with the `current_user <> 'scanpay_owner'` guard. Tests: `adr017_domain_schemas_are_owned_by_scanpay_owner` and `adr017_migrations_refuse_to_run_as_any_role_but_scanpay_owner`. The limit is documented: a superuser who runs `SET ROLE scanpay_owner` first passes the guard (ADR-017, implementation status) |
| 3 | No role is created. Each schema grants USAGE only to its own domain's producer and contract roles; `shared` also grants it to `shared_auth`, `shared_dispatcher` and `shared_job_runner` (ADR-017 A2, A3). Tests: `adr017_each_producer_uses_only_its_own_schema_and_creates_nothing` and `adr017_login_roles_alone_reach_no_domain_schema` |
| 4 | Not applicable: no tables |
| 5 | Not applicable: no tables |
| 6 | The role tests were written first and failed (red) before `bootstrap.sql` and the migrations existed. All 11 pass against PostgreSQL 17 |
| 7 | No Open decision is involved. The ten domains and ADR-017 are decided |
| 8 | New files; nothing earlier was merged |
| 9 | ADR-017 (implementation status), `migrations/README.md` and `docs/runbooks/database-roles.md`. 04 lists the schemas by domain already |
| 10 | Pending: complete on the pull request |
