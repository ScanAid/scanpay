# Deployment and staging verification checklist (G0 and G1)

Drafted by Claude on 27 Dec 2026. A procedure, not evidence: each run is recorded in its own file, as `refund-staging-run-2026-12-19.md` was, naming the commit, who ran it, and what was seen. Nothing here has been run. Deploys, configuration changes and migrations on staging need Mwapsam's approval each time.

**Which build each check needs.** `origin/main` (merge `f743854`) has returns and refunds, cash-up, stock, V25 tenders, reports, exports and customer records. It does **not** have N1 self-approval for refunds, V23 tax, the sale-to-customer link, offline sync, Restaurant or Transit; those are on `phase0/role-lock-adr-017-ci` and reach staging only after that branch's pull request is reviewed and merged. V4 below needs the merged branch; V1–V3 and V5 can run on either.

## A. Deployment checklist

### Before (each item ticked in the deploy record)

- [ ] Mwapsam has approved this deploy, naming the commit.
- [ ] The commit is on `origin/main`, and its CI run is green (`fmt, clippy, test`, `container`, `security: dependencies`, `security: secrets`). Link the run.
- [ ] Every migration in it has an approved self-review and a register row (06 §2A condition 8). For the pending branch: `migration-inventory-2026-12-27.md`.
- [ ] Read `docs/runbooks/deploy-order.md` for every migration in the deploy. If any is marked **Stop**, the worker is stopped before `migrate`.
- [ ] Staging `.env` checked for: `SCANPAY_ENV=staging`, `LOG_FORMAT=json`, `API_TRUSTED_PROXIES` set (docs/api/README.md "Behind a proxy"), `POS_RECORDED_TENDERS` as the configuration record says (off unless recorded otherwise). No values copied into the record.
- [ ] A database dump taken and copied off the host (no backups exist yet; migrations are forward-only).
- [ ] Note the image tag and commit now running, as the fallback.

### Deploy (on the host, in the compose directory)

`.github/workflows/deploy.yml` scripts steps 1–8, the dump and the record's facts (`docs/runbooks/staging-deploy.md`, Proposed 28 Dec 2026). The steps below remain the manual fallback.

1. `git fetch && git checkout --detach <commit>`, then confirm `git rev-parse HEAD` is the approved commit.
2. `export SCANPAY_IMAGE_TAG=<short commit>`
3. `docker compose --profile staging build migrate` (builds the image all three services use).
4. `docker compose --profile staging stop worker`
5. `docker compose --profile staging run --rm migrate`. Record the migrations it reports applying.
6. `docker compose --profile staging up -d --no-deps worker`. Check its log: started, dispatcher running, no "database newer than the build" warning beyond what is expected.
7. `docker compose --profile staging up -d --no-deps api`. Check `/health`.
8. Run the `Staging smoke` workflow against `https://scanpayzambia.com`. Link the run.
9. Apply any post-deploy step deploy-order names (for example, rebuilding report days).

### After

- [ ] The deploy record lists: commit, image tag, migrations applied, worker stopped and started (times), the smoke run, anyone or anything unusual.
- [ ] **If something fails:** a failed `migrate` leaves the schema as it was for that migration. Migrations run through SQLx's `Migrator` (`crates/infra/db/src/lib.rs`), which wraps each one in its own transaction unless the file says `-- no-transaction`, and none does (checked 27 Dec 2026). Earlier migrations in the same run stay applied. Restart the old image (`SCANPAY_IMAGE_TAG=<old> docker compose --profile staging up -d --no-deps worker api`) only if no migration was applied. Once one is applied, there's no down migration (V21): fix forward, or restore the dump with Mwapsam's approval.

## B. Verification procedures

General rules for every run:
- Follow `docs/api/README.md` for signing in, enrolling terminals and cashier sessions.
- Use a new test organization named "… (E2E test)", kept afterwards.
- Never record codes, tokens or phone numbers.
- Clean up afterwards: end cashier sessions, revoke terminals, end sign-ins by refresh reuse.
- Record status codes, refusal codes and ids.

### V1. Reports (G1 criterion 3; POS-17)

People: Owner, Cashier. One till.

1. Open a till session. Make three cash sales of known amounts. Void one open sale. Record a return of one line and pay out its refund (Owner approves).
2. `GET /v1/reports/sales?from=<today>&to=<today>` (Lusaka day) as the Owner. **Expect:** sales total = the two completed sales; the voided sale absent; returns and refunds shown once each, refunds beside net sales, not subtracted twice.
3. `GET /v1/reports/products` and `GET /v1/reports/cashiers` for the same day. **Expect:** quantities and the cashier's totals match step 1; paging by cursor works.
4. The same report for one branch, if the organization has branches (`branch_id` query). Then for a branch of another organization. **Expect:** refused.
5. `POST /v1/reports/rebuild` for today as the Owner, with an idempotency key. **Expect:** success, and totals unchanged. The same key again replays. A second rebuild within a minute is limited.
6. The rebuild as the Cashier. **Expect:** `403`.
7. A report as a Cashier or Viewer token. **Expect:** refused per DEC-31 (`sale.read`).
8. Owner checks `shared.audit_records` on the host for the rebuild (who, which day).

### V2. Exports (G1 criterion 3; POS-18)

1. As the Owner, for the V1 day: `GET /v1/exports/sales`, `/products`, `/returns`, `/cash-refunds` and `/till-sessions` (`from`/`to` except products). Save each file.
2. **Expect** for each:
   - a named CSV file;
   - sales has one row per line of each completed sale and nothing for the voided sale;
   - staff appear by id only;
   - figures match V1.
3. A period over 366 days. **Expect:** refused.
4. As a Cashier, and as a Viewer if one exists. **Expect:** `403`.
5. On the host: one audit record per export, with who, what and the period.
6. Open each file in a spreadsheet to confirm it reads cleanly. Note the encoding and separators.

### V3. Refund approved by a Manager (G1 criterion 1; gap 5 of the 19 Dec run)

People: Owner, Manager, Cashier, each with their own phone.

1. Cashier sells two items. The Manager records a return of one (`POST /v1/returns`).
2. Cashier requests a refund for its value (`POST /v1/cash-refunds`).
3. **The Manager approves it** (`GET /v1/approvals`, then `POST /v1/approvals/{id}/approve` with a reason). **Expect:** `200`; refund `authorized`.
4. A second refund requested **by the Manager** at a till, then approved by the Manager. **Expect:** `403 self_approval`. The Owner approves it instead.
5. Cashier pays out (`POST /v1/cash-refunds/{id}/execute`). **Expect:** `executed`. Expected cash goes down by the refund, and the till closes without variance on the right count.
6. A refund over the remaining refundable amount. **Expect:** `exceeds_refundable`, stored (the same key replays it).
7. On the host: the request, decision and payout are audited as separate steps, each naming the right person.

### V4. N1 self-approved refund (needs the merged branch)

People: one Owner, alone in a new organization; they also operate the till.

1. Sell, record a return, request a refund, then approve it as the same person. **Expect:** approved. The audit record's reason reads "self-approved: sole active member".
2. Invite and accept a second member. The Owner requests another refund and tries to approve it. **Expect:** `403 self_approval`.
3. Record both outcomes and the audit rows.

### V5. Recorded and split tenders (G1 criterion 4; POS-19)

**Part 1, setting off (the default):**
1. Confirm `POS_RECORDED_TENDERS` is unset or `false` in staging `.env`.
2. `POST /v1/sales/{id}/tenders` with a part-cash tender, then with `origin: recorded_external`. **Expect:** both refused `422 tender_kind_disabled`, and nothing recorded.
3. One cash tender for the whole amount. **Expect:** works as before.

**Part 2, setting on.** Mwapsam approved turning it on for staging on 2 Jan 2027 (section C). Run part 1 first, while it is still off.
1. Set `POS_RECORDED_TENDERS=true`, then `docker compose --profile staging up -d --no-deps api`.
2. A sale paid part cash, part recorded:
   - it stays open until covered;
   - change is worked out on the cash part only;
   - expected cash rises by the cash kept only.
3. The receipt lists each tender and labels the recorded one. Reports and the sales export total recorded money apart from cash.
4. Return everything and request a refund. **Expect:** the cash refund is capped at the cash the sale kept (`v25_cash_refunds_stay_capped_at_the_cash_a_sale_kept_across_partial_returns`).
5. Set the value back to what the configuration record says staging should run, and recreate the API.

### V6. Concurrency is not repeated on staging

Concurrent payouts and concurrent refund requests are proven by database tests: `pos15_concurrent_payouts_never_spend_the_same_cash_twice` and `pos15_concurrent_refund_requests_never_take_more_than_the_return_is_worth`. A race over the internet proves little (the 19 Dec run said the same).

## C. Configuration record (G1 criterion 4)

One row per environment, filled in when a value is set or changed:

| Environment | `POS_RECORDED_TENDERS` | Customer records reachable | Decided by | Date | Reason |
| --- | --- | --- | --- | --- | --- |
| staging | `true` (decided; **not yet set on the host**: whoever sets it adds the date here) | yes (no switch exists; see the V24 decision pack) | Mwapsam (recorded tenders only) | 2 Jan 2027 | Mwapsam's instruction. Split Restaurant bills and recorded card or mobile money payments are refused without it |
| production | not deployed | not deployed | | | |
