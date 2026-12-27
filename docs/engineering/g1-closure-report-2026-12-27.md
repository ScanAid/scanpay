# G1 closure report, 27 Dec 2026

Prepared by Claude for Mwapsam. Nothing here is accepted, nothing was committed, pushed or deployed, no migration was written, and no secret was read or changed. Each point is marked **verified** (checked in the repo or by a test run today), **assumption** (not checked, needs confirming), or **outstanding** (work not done).

Companion files: `g1-evidence.md` (the seven criteria), `secret-rotation-record.md`, `docs/decisions/2026-12-27-DEC-37-till-cash-rules-options.md`, `docs/decisions/2026-12-27-V24-customer-data-legal-basis-options.md`.

## 1. Concurrent refund-request test

- **Verified:** `pos15_concurrent_refund_requests_never_take_more_than_the_return_is_worth` was added to `crates/domains/retail/tests/refunds.rs`. It runs against real PostgreSQL, with the commands executed as `scanpay_app` through `CommandTx::run_pos`, and an 8-connection pool so the requests truly overlap. Five K10 requests race against a K30 return:
  - exactly 3 recorded and 2 refused `exceeds_refundable`, with no request failing outright;
  - 3 refund rows totalling K30;
  - 3 `cash_refund.requested` events;
  - 3 success audits and 2 refusal audits;
  - every key replays its own outcome without adding anything;
  - a key reused with another amount is `idempotency_conflict`.
- **Verified:** all 10 tests in `refunds.rs` pass. `cargo fmt --check` passes.
- **Verified: no defect found.** The command locks the sale row before summing refunds, and the `within_return` trigger repeats the check under the same lock as a database backstop. No production code was changed.
- **Superseded by section 7 (mutation check done): the test passed on its first run and was never seen failing at the time of writing.** I tried to prove it can fail by temporarily removing the sale-row lock and restoring the file from git. The tool's safety check blocked that, and I didn't try another way. Until that check is done, record it as evidence added after the code, as `pos07_*` was. Running it yourself takes a few minutes: drop `FOR UPDATE` from the `retail.pos_sales` lock in `request_cash_refund`, run the test, then `git checkout` the file. Expect either a race past the check or the trigger's `check_violation` surfacing as a database error.
- **Verified, existing defect:** `cargo clippy --workspace --all-targets -- -D warnings` fails on committed Transit code (`crates/domains/retail/src/db/transit_trip.rs:84`, 8 arguments; `too_many_arguments`). CI runs exactly this command, so **the working branch can't get a green CI run until it is fixed**. I didn't change it: it is outside this task, and the fix (an argument struct, or an explicit `allow` with a reason) is your call.
- Full workspace test run: see section 7.

## 2. Till cash sufficiency: proposed closure entry

**Evidence reviewed (verified):**
- `refund-staging-run-2026-12-19.md` defect 1 and "Retest after the fixes" (19 Dec 2026, 17:42–17:46 UTC, commit `baebbaf`, deployed by you after the smoke suite passed 20 of 20). It shows:
  - K24 payout with K5 in the till: `409 insufficient_cash`;
  - the same key replays the stored refusal;
  - the refund stays `authorized` and expected cash is unchanged;
  - after a sale, a new key pays and the next key gets `refund_not_authorized`.
- `baebbaf` and the refusal-audit fix `f04f1e3` are both in `origin/main`.
- The guard is unchanged in substance at today's HEAD: the payout locks the open till session `FOR UPDATE` and refuses through `payable_from`.
- `pos15_a_payout_is_refused_when_the_till_holds_too_little_cash` and `pos15_concurrent_payouts_never_spend_the_same_cash_twice` pass today.
- No staging rerun is needed for the closure: the retest already covered it.

**Limits to state in the entry:**
- Concurrent payouts were proven by the database test only, not on staging.
- `refund.rs` has changed since `baebbaf` (stock, V25 tenders, restaurant billing). The release build will be tested again by whatever staging run precedes merchant release, not by this retest.

**Proposed text** for defect 1 in `refund-staging-run-2026-12-19.md` and the 06 decision log. Not applied, for your approval:

> **Closed by Mwapsam on [date].** The release blocker "no insufficient-cash check on payout" is closed on: the fix in commit `baebbaf` (in `origin/main`); the staging retest of 19 Dec 2026 (17:42–17:46 UTC), which refused a K24 payout from a K5 till with `409 insufficient_cash`, replayed the stored refusal, left the refund `authorized` and the till's expected cash unchanged, then paid on a new key once the till held enough; and the tests `pos15_a_payout_is_refused_when_the_till_holds_too_little_cash` and `pos15_concurrent_payouts_never_spend_the_same_cash_twice`, passing on the working branch on 27 Dec 2026. Concurrent payouts are proven by the database test only. This closes the defect; it is not acceptance of G1 criterion 1 or of merchant release, and nothing here is Verified.

**Also open in the same staging record, and not part of this closure:**
- Defect 3: the Owner's own K12 refund, still pending. The organization has two active members, so N1 doesn't apply, and it waits for a second approver.
- Defect 5: the Manager role not exercised on staging.
- Defect 6: refusal audits, fixed and seen on staging, but "closing it is Mwapsam's decision" is still unrecorded.

## 3. Secret rotation

`secret-rotation-record.md` now lists:
- every secret, with every service and process that reads it;
- two compose behaviours that matter. **Editing any role password in `.env` makes the next plain `up` recreate PostgreSQL**, and `up api` without `--no-deps` reruns `migrate`;
- an ordered procedure: GitHub, then Cloudflare, then host login, then the three database roles one at a time, then `AUTH_HASH_KEY`, then the superuser password with a planned PostgreSQL restart, then Africa's Talking, then test-run sessions;
- a check for each step, and the access needed.

Two items were missing from the first draft and are now included: live refresh tokens left from staging and load-test runs, and the GitHub and Cloudflare accounts.

**Assumptions to confirm on the host:**
- `docker compose exec postgres psql` signs in over the local socket without a password.
- Africa's Talking invalidates the old key when a new one is made.
- Whether a Cloudflare tunnel token or a git deploy key exists on the host.

**What you provide, to whoever rotates:**
- SSH to the host with `docker compose` rights.
- Write access to staging `.env`.
- The PostgreSQL superuser name.
- Admin access to Africa's Talking, Cloudflare and GitHub `ScanAid`.

Claude needs none of it.

## 4. G1 evidence

See `g1-evidence.md`, sections "What is missing, by kind" and "Work left". In short:

- **Missing functionality:** none for criteria 1–4. Criteria 5–7 aren't code.
- **Missing evidence:**
  - the seen-failing check for the new test;
  - a staging run of reports and exports;
  - the `POS_RECORDED_TENDERS` configuration record;
  - the restore runbook and drill;
  - the two review records;
  - a linked green CI run, with its test report, on the commit being accepted.
- **Needs staging:**
  - reports and a rebuild;
  - each export;
  - an N1 self-approved refund;
  - a refund approved by a Manager;
  - the restore drill.
- **Code location (verified):** everything G1 relies on is in `origin/main`. The working branch adds 38 unmerged migrations (sale-to-customer link, tax, offline sync, Restaurant, Transit).

## 5. Owner decisions prepared

- **DEC-37:** adopt the built default, add thresholds (a migration and a deliberate narrowing of R7), or add rounding (a migration plus report and tax effects). No figures are proposed: they are finance's.
- **V24 legal basis:**
  - A. settle it with legal advice;
  - B. put customer records behind a switch that is off by default (no migration, 1–2 days);
  - C. accept G1 now and carry the basis as a pilot-entry item;
  - D. remove from scope.

  The pack also raises a tension: customer records are live with no switch while their legal basis is Open, which sits awkwardly with OPEN-CODE. You decide which reading governs.

## 6. Deployment review

**What exists (verified):**
- `.github/workflows/deploy.yml` contains only a trigger (`push` to `main`, `workflow_dispatch`) and **no jobs**. It deploys nothing.
- **Assumption:** GitHub treats a workflow with no jobs as invalid and shows a failed or invalid run on each push to `main`. Worth checking in the Actions tab.
- Deploys are manual on the host. `compose.yaml`'s `staging` profile builds the image on the host from the checked-out code (`build: .`, tag `local` unless `SCANPAY_IMAGE_TAG` is set), runs `migrate`, then starts `api` and `worker`.
- `staging-smoke.yml` (run by hand) and `ops/smoke/smoke.sh` check a deploy.
- `docs/runbooks/deploy-order.md` requires stopping every worker before `migrate` for seven listed migrations. It is "a requirement, not a rehearsed procedure".

**Risks in the current method:**
1. **Condition 8 (06 §2A): `apps/migrate` applies only migrations from a build of reviewed `main`.**
   - Building on the host from whatever is checked out doesn't enforce that.
   - Today's working branch holds 38 migrations whose self-reviews say "no pull request yet". Deploying it would break condition 8.
2. **Order:** a plain `docker compose --profile staging up -d --build` runs `migrate` while the old worker may still be running. That is the case deploy-order forbids. **Assumption:** compose doesn't stop the old worker before running a dependency.
3. **No backup before migrating.** Migrations are forward-only (V21), and no backups or point-in-time recovery exist yet.
4. **No rollback image.** The tag is `local`, overwritten by each build.
5. **No deploy record** naming the commit, the migrations applied and the workers stopped, which deploy-order asks for.
6. `API_TRUSTED_PROXIES` must be set to Cloudflare's ranges on staging, or the sign-in limits count every client as Cloudflare (g0-evidence).

**What a safe manual deploy needs** (proposed, for your approval; nothing done):
1. The commit is on `origin/main` with green CI. That needs the clippy fix and a merged pull request first.
2. Check out exactly that commit on the host, and set `SCANPAY_IMAGE_TAG` to its short SHA.
3. Dump the database off the host.
4. `docker compose --profile staging build migrate`. This builds the one image all three services use.
5. `docker compose --profile staging stop worker`.
6. `docker compose --profile staging run --rm migrate`.
7. `docker compose --profile staging up -d --no-deps worker`.
8. `docker compose --profile staging up -d --no-deps api`.
9. Run the `Staging smoke` workflow.
10. Write a deploy record: commit, image tag, migrations applied, workers stopped and started, and the smoke run link. For this branch's migrations, also follow deploy-order's rules on rebuilds and organization creation.

**Later, if wanted:** an automated deploy needs
- the image built in CI and pushed to a registry by digest;
- a GitHub environment with a required reviewer;
- an SSH deploy key stored as a GitHub secret, with the host restricted to running the deploy;
- the same stop, migrate, start order scripted.

That is a design change for ADR-008 or a new ADR, and waits for the host decision (Infratel is pending; staging currently runs at `scanpayzambia.com`).

**Access needed for a deploy:** the same SSH and `.env` access as for rotation, plus permission to merge to `main`.

## 7. Full test suite and follow-up (updated later on 27 Dec 2026)

- **Verified:** `cargo test --workspace` on the working copy, against PostgreSQL 17 with the real roles: 142 test binaries, **1,453 passed, 0 failed, 0 ignored** (exit 0).
- **Verified:** the clippy failure is fixed by one line, `#[allow(clippy::too_many_arguments)]` on `schedule_transit_trip` (the pattern of seven other command functions; no behaviour change). `cargo clippy --workspace --all-targets -- -D warnings` and `cargo fmt --check` pass.
- **Verified, mutation check** (isolated worktree, since removed): with the sale lock removed, the new test fails. The `within_return` trigger refused the excess with `23514`, so the database backstop held even with the application guard broken. With the lock in place, it passes.
- **Verified:** the new test and the other 9 refund tests pass on `origin/main` (`f743854`).
- See also `migration-inventory-2026-12-27.md`, `staging-verification-checklist.md` and `independent-review-templates.md`.

## Prioritised actions

**You (Mwapsam):**
1. Approve or amend the till cash closure entry (section 2).
2. Decide how to handle the clippy failure in Transit code, so CI can go green.
3. Rotate secrets using the procedure (`secret-rotation-record.md`), or name who will.
4. Decide V24 (A–D) and DEC-37.
5. Decide how G1 criteria 6–7 are met: an independent reviewer, or a rewritten gate that also replaces condition 8's exit.
6. Confirm the host (ADR-008). Backups, the restore drill and the deploy method depend on it.
7. Optionally, run the seen-failing check for the new test (section 1), or allow Claude to.

**Engineering:**
1. Fix clippy; open a pull request for the working branch; green CI; merge after your review. This is condition 8 for its 38 migrations.
2. Deploy `origin/main` to staging by the safe procedure, with a deploy record.
3. Staging runs: reports and a rebuild, exports, an N1 self-approved refund, a Manager approval.
4. The `POS_RECORDED_TENDERS` configuration record.
5. Once the host is confirmed: backups and point-in-time recovery, the restore runbook, and the drill.
6. Implement `deploy.yml` properly, or delete it.

**Evidence still missing for G1:**
- Criterion 1: the seen-failing check and the closure entry.
- Criterion 2: DEC-37 recorded, or the default accepted explicitly.
- Criterion 3: a staging run.
- Criterion 4: the configuration record and the V24 position.
- Criterion 5: the drill record.
- Criteria 6–7: review records.
- All: a green CI run linked, and owners' acceptance.
- Also: G0 itself.
