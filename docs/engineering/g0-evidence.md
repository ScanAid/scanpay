# G0 evidence tracker

G0 passes only when every criterion in 06 §4 is accepted by its owner, and 05 §4 adds that every control marked G0 is implemented and verified. This file collects the evidence for each one, so the owners can review it. It accepts nothing by itself. Status words follow `docs/engineering/verification.md`.

Last updated 19 Dec 2026.

## 06 §4 criteria

| # | Criterion | Evidence | Status | Gaps | Accepts |
| --- | --- | --- | --- | --- | --- |
| 1 | Every Phase 1 requirement proven by tests written first | Traceability below; staging run `g0-staging-run-2026-12-19.md` | Locally tested; staging run passed (accepted by Mwapsam 19 Dec 2026) | USR-04 not built; TEAM-07 waits for U6. The automated smoke suite (`ops/smoke/smoke.sh`, 20 checks; passed against staging by hand 19 Dec 2026; the CI steps that run it in the `container` job and the `Staging smoke` workflow are **prepared, not verified** until a GitHub run confirms them) never signs in, because a sign-in needs an SMS code, so the authenticated journey is still a run by hand | Engineering lead |
| 2 | Cross-tenant suite passes on every endpoint, as the real roles | `apps/api/src/isolation.rs`: `r08_no_operation_reaches_another_organizations_records` sends every documented operation as another organization's Owner or cashier through the router the server mounts, as `scanpay_app`; A's records answer as unknown ones do, lists hold none of A's, and A is unchanged afterwards. A new endpoint fails it until it gets a case. Plus the per-module `r08_*` tests and `shr_01`–`shr_03` | Locally tested (added 19 Dec 2026) | Not independently reviewed | Security owner |
| 3 | Sale completes only when the server finds it fully paid; cash received, applied and change recorded separately; underpayment refused | `pos04_*`, `p03_client_*_mismatch_is_refused`, `p04_underpaid_tender_is_refused`, `pos_03_overpayment_is_change_never_applied`, `pos_04_underpaid_cash_is_refused`, `v29_cash_is_conserved_and_phase_1_takes_cash_only` | Locally tested; staging step 9 | Not independently reviewed | Engineering lead + finance |
| 4 | Voids only before tender, with a reason; completed sales never edited | `cr_v20_*`, `p05_void_after_tender_is_refused`, `p15_a_racing_tender_and_void_have_exactly_one_winner`, `p16_tender_on_a_voided_sale_is_refused`, `v20_a_cashier_voids_only_their_own_sales_and_a_manager_any_on_the_till` | Locally tested; staging step 9 | Not independently reviewed | Engineering lead |
| 5 | Idempotent sale submission: same key, same result; same key, different body refused | `pos07_concurrent_submissions_of_one_sale_record_it_once` (added 19 Dec 2026: simultaneous duplicates give one sale, one tender, one receipt; a simultaneous different body is refused once), `the_same_sale_id_with_other_lines_is_an_idempotency_conflict`, `shr_04`–`shr_06`, `tx_11` | Locally tested; staging step 9 | Not independently reviewed | Engineering lead |
| 6 | Receipt numbers organization-unique, server-issued; reprints recorded as events | `v28_*`, `pos09_*`, `p_two_reprints_at_once_never_share_a_number`, `the_producer_never_edits_or_deletes_a_reprint_or_a_receipt` | Locally tested; staging step 11 | Not independently reviewed | Engineering lead |
| 7 | API contract published and passing | `docs/api/openapi.yaml`; `every_route_is_documented_in_the_openapi_document`, `the_openapi_document_is_valid_yaml`; (19 Dec 2026) `apps/api/src/contract.rs`, a test layer in `crate::app` that checks every response any router test receives from a documented operation (status documented, body matches the schema, refusal code named by the documented response); `g0_7_every_documented_operation_succeeds_as_documented` (`apps/api/src/contract_walk.rs`) takes all 45 operations down their success paths and fails if one has no checked success | Locally tested, all passing | Not every documented refusal status is produced by some test (only the ones tests reach are checked); the `test-report` artifact step is **prepared, not verified** (added 19 Dec 2026; the first CI run must confirm it executes and keeps the report); not independently reviewed | Engineering lead |
| 8 | No secrets in repo or logs; old secrets rotated | CI `security: secrets` (gitleaks, full history), with a step to keep its redacted JSON report as the `gitleaks-report` artifact (added 19 Dec 2026; **prepared, not verified** until a CI run keeps it); logging rules in `CLAUDE.md` | Partly | No rotation record filed yet; the first CI scanner report is not yet filed | Security owner |

## 06 §2A checklist

| Item | Status | Notes |
| --- | --- | --- |
| Cargo workspace, CI (build, test, clippy, fmt, audit) | Implemented | `.github/workflows/ci.yml`: `check`, `container`, `security: dependencies` (advisories, bans, sources), `security: secrets`. Licence checks wait for an allow-list (Open) |
| Reproducible container | Implemented | CI `container` job builds and smoke-runs the staging stack |
| Staging environment: TLS edge, backups and PITR, trace collector, confirmed host (ADR-008) | Partly | TLS through Cloudflare; backups, PITR and the trace collector not evidenced; ADR-008 host unconfirmed |
| Service roles and grants (ADR-017); RLS forced; tenant suite as the real roles | Implemented | `crates/infra/db/tests/roles.rs`; criterion 2. ADR-017's engineering-lead and security review still owed |
| Per-domain command keys with stored refusals | Implemented | `shr_04`–`shr_07`, `tx_08`, `tx_11` |
| Transactional outbox and Postgres job queue | Outbox implemented; job queue not applicable for G0 | Outbox and dispatcher built. The job queue is recorded as not applicable for G0 (Mwapsam, 19 Dec 2026): no Phase 1 behaviour needs scheduled or deferred work beyond outbox delivery. It is built with the first feature that needs one (ADR-003, Proposed) |
| Authentication, sessions, device registration, authorization, rate limiting (05 §4) | Partly | Sign-in, refresh rotation, device enrollment, per-command permissions built. Rate limits: OTP per phone, enrollment codes per address, and (19 Dec 2026) every authenticated request per user, per terminal and per organization (`apps/api/src/limits.rs` unit tests; `apps/api/src/limited.rs` through the router, including `p13_a_refused_request_has_no_effect`); the quotas were accepted by Mwapsam on 19 Dec 2026 and are counted per API process. Sign-in, verification and refresh per client address (19 Dec 2026; `requesting_codes_is_limited_per_address`, `verifying_and_refreshing_are_counted_separately_and_before_the_body_is_read`, `behind_trusted_proxies_each_client_is_counted_by_its_own_address`, `p13_a_refused_sign_in_request_has_no_effect`); its quotas were accepted by Mwapsam on 19 Dec 2026, and staging needs `API_TRUSTED_PROXIES` set before they count real clients separately. Not built: account recovery (USR-04) |
| Secret store, audit log, observability baseline | Partly | Audit log built (R9); no managed secret store (staging reads `.env`); OTLP export built, no collector evidenced |
| Phase 1 API contract published, with contract tests in CI | Implemented | See criterion 7: the contract checks run inside `cargo test`, so CI runs them |
| Sale, cash and receipt rules enforced in code and database | Implemented | Criteria 3–6 |
| Baseline performance measurements (05 §6) | Passed (staging baseline accepted by Mwapsam as engineering lead, 19 Dec 2026; not independently reviewed) | Load generator `apps/loadgen` (settings, percentiles and report unit-tested). Staging run on 19 Dec 2026: 4 terminals, 844 requests, none failed, every till's cash matched; sale create p95 440 ms, tender p95 406 ms, receipt read p95 411 ms, owner's sales list p95 595 ms, end to end over the internet (`/health` alone takes about 290 ms). Provisional targets set the same day: p95 ≤ 750 ms and p99 ≤ 1,200 ms for create, tender and receipt read; p95 ≤ 900 ms and p99 ≤ 1,500 ms for the owner's sales list. The sales-list gap was first put down to loadgen not asking for compression; Run 3 (loadgen asking for gzip, 837 requests, none failed, every operation inside its target) disproved that. The extra time comes after the first byte; the leading explanation was the uncompressed answer on the leg from the server to Cloudflare. Run 4, after the API began compressing its answers (837 requests, none failed), brought the list's p50 from 517 ms to 353 ms, in line with the other reads (investigation Open until Mwapsam closes it). Local laptop run for reference. Not shown: maximum capacity (several organizations), a long run, real devices on mobile networks, all deferred and not blocking G0. `docs/engineering/performance-baseline.md` |

## Phase 1 traceability

| Requirement (01) | Tests | Evidence level |
| --- | --- | --- |
| POS-01 tills, devices, cashier sessions | `pos01_*`, `pos24_issue_enroll_list_and_revoke`, `shr_17`–`shr_20`, `shr_26`, `dec31_only_roles_that_operate_tills_start_cashier_sessions`, `r10_only_the_opener_or_an_owner_or_manager_closes_a_session` | Locally tested; staging |
| POS-02 sale created open, then tendered | `pos02_*`, `pos02_pos04_*` | Locally tested; staging |
| POS-03 cash only, separate figures | `p03_*`, `pos_03_*`, `v29_*` | Locally tested; staging |
| POS-04 completion only when the server finds it paid | `pos04_*`, `pos_04_*`, `p04_*` | Locally tested; staging |
| POS-05 completed sales never edited | `cr_v20_a_completed_or_voided_sale_never_changes_again` | Locally tested |
| POS-06 voids before tender | `cr_v20_*`, `pos_06_*`, `p05_*`, `p15_*`, `p16_*`, `v20_*` | Locally tested; staging |
| POS-07 device sale id, idempotent | `pos07_*`, `a_sale_id_must_be_a_fresh_uuid_v7`, `the_same_sale_id_with_other_lines_is_an_idempotency_conflict` | Locally tested; staging |
| POS-08 receipt numbers | `v28_*`, `pos08_dec31_r8_who_reads_a_receipt` | Locally tested; staging |
| POS-09 reprints | `pos09_*`, `p_two_reprints_at_once_never_share_a_number` | Locally tested; staging |
| POS-10 minimum catalogue | `pos10_*` | Locally tested; staging |
| POS-11 walk-in only | No customer fields exist; nothing to test | Implemented by absence |
| POS-12 no tax lines | No tax fields exist; nothing to test | Implemented by absence |
| POS-16 cash-up variance approval (built early from Phase 2) | `dec37_*`, `r04_*`, `r07_*`, `dec31_the_only_member_approves_their_own_count` | Locally tested; staging |
| USR-01 registration | `verifying_issues_a_session_that_authenticates_and_is_never_cached`, `shr_21_*` | Locally tested; staging |
| USR-02 authentication and sessions | `sign_in.rs` API tests, `refreshing_rotates_and_a_replay_is_401_unauthenticated`, `concurrent_refreshes_with_one_token_rotate_once`, `r01_*` | Locally tested; staging |
| USR-03 role-based authorization | `dec31_*`, `tx03_*`, `tx_03_*`, `tx_10_*`, `r05_*` | Locally tested; staging |
| USR-04 recovery, session revocation, notifications | Cashier-session revoke only (`r08_dec31_only_an_owner_or_manager_revokes_and_only_in_their_organization`) | **Not built.** Policy in `docs/decisions/2026-12-19-USR-04-recovery-options.md`, revision 2, Open; blocked until it is accepted, the 05 §4 support-check question is resolved, and its shared migration passes condition 8 |
| USR-05 tenant isolation on every request | Criterion 2 | Locally tested; staging |
| TEAM-01 roles | `dec31_the_roles_are_the_five_system_roles`, `dec31_role_permissions_are_the_decided_matrix` | Locally tested |
| TEAM-02 server-side authorization | `dec31_*`, `r10_dec31_and_r08_refusals_reach_the_client_with_their_codes` | Locally tested; staging |
| TEAM-03 invitations for the invited phone, expiring | `team_01_*`, `an_invitation_is_for_its_phone_only_and_only_until_it_expires` | Locally tested; staging |
| TEAM-04 at least one active Owner | `team_04_the_only_owner_cannot_demote_suspend_or_remove_themselves`, `team_04_a_manager_cannot_demote_suspend_or_remove_an_owner`, `team_04_two_owners_changing_each_other_at_once_leave_one_active_owner` (organization's `tests/team.rs`, 19 Dec 2026; added as evidence for existing code); `org07_the_last_active_owner_cannot_be_suspended` for the commit-time check. Shown 19 Dec 2026: with the access-head lock removed, the concurrent test fails on the commit-time check, so both guards are exercised | Locally tested |
| TEAM-05 Owner or Finance needs another Owner's approval | Built 20 Dec 2026, test first: step-up bound to one command (`step_up_tables.rs`, `member_command.rs`), the request, approval, recheck and withdrawal (`organization/tests/role_change.rs` 6, `workflow/tests/role_change_approval.rs` 3, API `team_05_*`, contract walk, isolation). Migrations `20261219000009`–`0010` self-reviews approved by Mwapsam 20 Dec 2026; not run on staging | Built; awaiting CI on the pull request and a staging run |
| TEAM-07 branches | U6 Open | Not built |

Tests named here were not all written before their code: `pos07_*` and the isolation suite were added on 19 Dec 2026 as evidence for code that already passed them.
