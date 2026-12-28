# Independent review templates (G1 criteria 6 and 7; G0 security-owner rows)

Drafted by Claude on 27 Dec 2026. Empty templates: a reviewer fills one in and it becomes the "review record naming the reviewers" 06 §5 asks for. **The reviewer must be someone other than Mwapsam and other than Claude:** these reviews exist because everything so far was built and self-reviewed by one person with Claude's help (06 §2A condition 8). Copy a template into its own file, `review-<scope>-<date>.md`, rather than filling it in here.

How findings are handled, for every template:
- Each finding gets an id, a severity and a resolution.
- A finding is closed only when its fix has a test and **the reviewer** confirms it. Mwapsam's acceptance alone doesn't close it.
- Fixes follow the normal process: TDD, a new migration rather than an edit (V21), and condition 8 until it ends.
- Nothing becomes Verified until its findings are closed (`verification.md`).

---

## Template A. Shared-domain specification and transaction primitives (G1 criterion 6)

**Scope:** 04 §8.0 (shared domain), 05 §4 (transaction primitives TX-1 to TX-12, the error table, refusal audit records), `crates/tx`, `crates/domains/shared`, and the CR-1 to CR-11 check named in 06 §5.

**Reviewer:** name, organization, relevant experience, independence statement (no part in writing the code or the self-reviews).
**Dates:** start, end. **Commit reviewed:** `<sha on origin/main>`.

**Materials given to the reviewer:**
- 04 §8.0, 05 §2 and §4, ADR-017, `docs/decisions/2026-12-17-R-04-R-11-options.md`;
- `crates/tx/src/`, `crates/domains/shared/src/`, `crates/infra/db/tests/roles.rs`, `apps/api/src/isolation.rs`;
- `g0-evidence.md`.

| # | Question | Answer and evidence | Finding ids |
| --- | --- | --- | --- |
| A1 | Can any code path write a tenant row without `SET LOCAL app.organization_id` coming from the authenticated session? | | |
| A2 | Is authorization always checked before the command key is stored (TX-8), so an authorization refusal is never replayed? | | |
| A3 | Does a business refusal roll back to the savepoint, store the refusal, and write a refusal audit for sensitive commands? | | |
| A4 | Same key with a different body: always `idempotency_conflict`, under concurrency too? | | |
| A5 | Serialization failures and deadlocks: whole transaction rolled back and retried a bounded number of times; a lost connection treated as unknown? | | |
| A6 | Outbox written in the same transaction as the change; consumers deduplicate by event id and order by aggregate version? | | |
| A7 | Session, refresh rotation and replay detection; cashier tokens; step-up bound to one command | | |
| A8 | Each binary refuses superuser, BYPASSRLS and schema-owning roles (ADR-017) | | |
| A9 | `clock_timestamp()` captured once after locks; no `now()` in a check | | |
| A10 | CR-1 to CR-11 (06 §5): one row each | | |

**Findings:**

| Id | Severity (critical / high / medium / low / note) | Where | What | Proposed fix | Fix commit and test | Reviewer confirmed (date) |
| --- | --- | --- | --- | --- | --- | --- |

**Reviewer's conclusion:** pass, pass with findings open, or fail. Signature and date.

---

## Template B. Migrations and ADR-017 (G1 criterion 7)

**Scope:** every migration in `solo-migration-register.md` (91 on 27 Dec 2026, plus any added since), `ops/postgres/bootstrap.sql`, `docs/runbooks/database-roles.md`, ADR-017. Ends the solo-development rule.

**Reviewer:** PostgreSQL and security experience; name; independence statement.
**Commit reviewed:** `<sha>`. **PostgreSQL version used:** 17.x.

**Method agreed before starting:**
- Read each migration against the 18-item checklist in `migration-inventory-2026-12-27.md`.
- Run the adversarial statements (direct UPDATE or DELETE, an illegal transition, a write to another organization's row, another domain's table) as `scanpay_app` and `scanpay_worker`.
- Run each backfill against a copy of staging data.

**Per-migration log** (one row each; a migration with no findings still gets a row):

| Migration | Items 1–18 checked | Adversarial statements run | Findings | Result |
| --- | --- | --- | --- | --- |

**ADR-017:**

| # | Question | Answer | Findings |
| --- | --- | --- | --- |
| B1 | Role layout: owner, producers, contract roles, `shared_*` roles, runtime logins; is any grant broader than needed? | | |
| B2 | Can a runtime login reach a role that owns a schema or table (directly or by membership)? | | |
| B3 | `SECURITY DEFINER` functions: fixed `search_path`, PUBLIC revoked, minimal owner | | |
| B4 | RLS forced on every tenant table; any table missing a policy? (query `pg_class.relforcerowsecurity`) | | |
| B5 | Bootstrap and role-password handling (`ops/postgres/initdb`, runbook) | | |

**Findings:** same table as template A.

**Register update:** when each finding is closed, the migration's "Independent review" column in `solo-migration-register.md` changes from "Pending" to "Reviewed <date>, <record file>". Earlier columns are never edited.

---

## Template C. Security owner acceptance of G0 criteria 2 and 8

The security owner is named in 06 §5. While solo, Mwapsam signs, but criterion 2 says "not independently reviewed" in `g0-evidence.md`. Mwapsam decides whether template A's reviewer also covers it.

| Criterion | Evidence inspected (files, CI run link) | Gaps accepted, with reason | Accepted by | Date |
| --- | --- | --- | --- | --- |
| G0-2 Cross-tenant suite on every endpoint, as the real roles | `apps/api/src/isolation.rs` run in CI `<link>`; `roles.rs` | | | |
| G0-8 No secrets in repo or logs; old secrets rotated | `gitleaks-report` artifact `<link>`; `secret-rotation-record.md` with every row filled | | | |

---

## Template D. Restore drill record (G1 criterion 5)

| Field | Value |
| --- | --- |
| Date, who ran it, who observed | |
| Backup used (time, type: dump, base backup plus WAL) | |
| Target (a separate database or host, never staging's live database) | |
| Point in time restored to | |
| Time taken | |
| Checks after restore: one merchant's sales, refunds, till sessions and audit records match the source as of that time; RLS still forced; roles and grants intact (`roles.rs` gate tests pass against it) | |
| Problems found | |
| Accepted by (operations lead) and date | |
