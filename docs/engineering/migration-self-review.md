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

### `20261217000010`: shared organizations, audit records, outbox and `organization_v1`

- **Status:** drafted by Claude on 17 Dec 2026 from the evidence below. **Approved by Mwapsam, 17 Dec 2026** (engineering approval under the solo-development rule; not independent assurance). Item 10 is still to be completed on the pull request: it doesn't merge until CI is green there.
- **Also changes `ops/postgres/bootstrap.sql`:** each `<domain>_contract` role is granted to `scanpay_owner` `WITH INHERIT FALSE, SET TRUE`, so a migration can hand a view to it. Existing databases must run the role script again before this migration (runbook).

| # | Evidence |
| --- | --- |
| 1 | `20261217000010_shared_organizations_audit_outbox.sql` creates objects in `shared` only. No foreign keys at all |
| 2 | Opens with the `current_user <> 'scanpay_owner'` guard. Tables, the trigger function and the view are created by `scanpay_owner`; the view is then handed to `shared_contract`. Test: `shared_tables_are_owned_by_scanpay_owner_with_rls_forced` |
| 3 | No role created. Grants: USAGE on `shared` to every producer (owner decision, 17 Dec 2026); `shared_producer` SELECT, INSERT and UPDATE (status, version) on `organizations`; every producer INSERT on `audit_records` and INSERT on the envelope columns of `outbox_events`; `shared_dispatcher` SELECT and UPDATE of `published_at`, `attempts`, `last_error`, `dead_lettered_at` (ADR-017 A3; `dead_lettered_at` added because dead-lettering is a delivery step, 04 §8.0.6); `shared_contract` SELECT on `organizations` and CREATE on `shared` (to own its views); SELECT on `organization_v1` to every producer. Tests: `adr017_each_producer_uses_its_own_schema_and_shared_and_creates_nothing`, `adr017_owner_reaches_contract_roles_only_by_set_role`, `shr_08_producer_cannot_write_another_schema`, `dispatcher_sees_every_organization_and_updates_delivery_columns_only` |
| 4 | All three tables have ENABLE and FORCE ROW LEVEL SECURITY with policies on `current_setting('app.organization_id', true)`. `organizations` is keyed by `id` (it is the tenant). The dispatcher's policies are `USING (true)` by design (A3). Tests: `shr_01`, `shr_02`, `shr_03`, `audit_and_outbox_take_inserts_only_for_own_producer_and_organization`, `organization_v1_shows_only_the_sessions_organization` |
| 5 | `audit_records` and `outbox_events` grant no UPDATE or DELETE to any producer; the dispatcher may update delivery columns only. Tests: `shr_09_producer_cannot_read_update_or_delete_audit_or_outbox`, `alter_table_refused_to_every_runtime_role` |
| 6 | The 12 tests in `crates/infra/db/tests/shared_tables.rs` and the two changed role tests were written first and failed (red) before the migration and the role-script change; all pass against PostgreSQL 17 |
| 7 | Built only what is decided: CR-2 adds no `verification_status`; ADR-019's safe default (INSERT only); status moves forward only, with no reinstatement (owner, 17 Dec 2026). Branches (U6), devices and cashier sessions (ADR-018), users and sessions, command keys, `processed_events` and jobs are not in it |
| 8 | A new file; no earlier migration is changed |
| 9 | 04 §8.0 (built note), ADR-017 implementation status, the runbook, the shared README, 06 decision log, `CLAUDE.md` |
| 10 | Pending: complete on the pull request |

### `20261217000011`: shared users, identifiers, credentials, sessions and OTP challenges

- **Status:** drafted by Claude on 17 Dec 2026 from the evidence below. **Approved by Mwapsam, 17 Dec 2026**, including the A2 refinement below (engineering approval under the solo-development rule; not independent assurance). Item 10 is still to be completed on the pull request: it doesn't merge until CI is green there.
- **Also changes `ops/postgres/bootstrap.sql`:** `shared_auth` is granted to `scanpay_owner` `WITH INHERIT FALSE, SET TRUE`, so a migration can hand the lookup functions to it. Existing databases run the role script again before this migration (runbook).
- **Departs from ADR-017 A2's wording, approved with this self-review:** EXECUTE on the lookup functions goes to `shared_producer`, not `scanpay_app`. Calling a function in `shared` needs USAGE on the schema, and giving that to the login role would break the tested rule that a login role alone reaches no schema. The API calls the functions after `SET ROLE shared_producer`.

| # | Evidence |
| --- | --- |
| 1 | `20261217000011_shared_users_sessions.sql` creates objects in `shared` only. Its foreign keys stay inside `shared` (identifiers, credentials and sessions to `users`; sessions to `user_credentials`) |
| 2 | Opens with the `current_user <> 'scanpay_owner'` guard. Tables and trigger functions are owned by `scanpay_owner`; the five lookup functions are handed to `shared_auth`. Tests: `auth_tables_are_owned_by_scanpay_owner_with_rls_forced`, `auth_functions_are_definer_owned_by_shared_auth_for_shared_producer_only` |
| 3 | No role created. `shared_producer`: SELECT and INSERT on `users`, `user_identifiers`, `user_credentials`, `user_sessions`, with UPDATE on named columns only (never ids, keys, token hashes or a session's `organization_id`), and EXECUTE on the five functions. `shared_auth`: SELECT on users, identifiers and sessions; SELECT, INSERT and UPDATE (attempts, consumed_at) on `otp_challenges`; CREATE on `shared` to own its functions. No other domain gets anything. Tests: `other_domains_reach_no_identity_table_or_function`, `otp_challenges_are_reached_only_through_functions`, `adr017_owner_reaches_contract_roles_and_shared_auth_only_by_set_role` |
| 4 | These are user tables, not tenant tables: RLS is forced on all five and keyed to `app.user_id` (own user only) for `shared_producer`; `shared_auth` reads through its definer functions only (A2). `otp_challenges` has no policy for any runtime role. Tests: `a_user_sees_and_writes_only_their_own_rows` (including no rows without a user context), `user_by_phone_finds_verified_identifiers_only` |
| 5 | Not append-only tables, but revocation, rotation, verification and OTP consumption are final once set (`shared.set_once` trigger), a closed user stays closed, and no DELETE is granted. Test: `revocations_and_closure_are_final_and_session_organization_is_fixed` |
| 6 | The 12 tests in `crates/infra/db/tests/auth_tables.rs` and the changed role test were written first and failed (red) before the migration and the role-script change; all pass against PostgreSQL 17 |
| 7 | Built only what is decided: opaque access tokens, lookup-then-context and the auth-tables-only scope (owner, 17 Dec 2026); OTP rules from 05 §4 (single use, at most ten minutes, five attempts). PIN credentials (ADR-018), `user_holds` (Phase 2) and `user_identifiers_v1` (with invitations) are not in it. Token lifetimes are set by the server, not the schema |
| 8 | A new file; no earlier migration is changed |
| 9 | 04 §8.0 (built note and column changes), ADR-017 implementation status, the shared README, 06 decision log, `CLAUDE.md` |
| 10 | Pending: complete on the pull request |
