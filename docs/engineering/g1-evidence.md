# G1 evidence tracker

G1 (Phase 2, retail operations) passes only when every criterion in 06 §5 "G1 Retail operations" is accepted by its owner, and G0 has passed first (06 §3). This file collects the evidence for each criterion so the owners can review it. It accepts nothing by itself. Status words follow `docs/engineering/verification.md`.

**Drafted by Claude on 27 Dec 2026 from the test files and staging records named below. Not yet reviewed by Mwapsam. No criterion is accepted, and G1 has not passed.**

**Where the code is (27 Dec 2026).** Everything G1's criteria rely on is in `origin/main`: returns and refunds, cash-up, stock, V25 tenders, reports, exports and customer records (`20261224000006`). The working branch `phase0/role-lock-adr-017-ci` is 17 commits ahead, with 38 migrations not yet merged: the sale-to-customer link, V23 tax, offline sync, Restaurant and Transit. Staging evidence must name the commit it ran against. CI's clippy step currently fails on that branch (`crates/domains/retail/src/db/transit_trip.rs:84`, `too_many_arguments`), so the branch couldn't merge; a one-line `#[allow(clippy::too_many_arguments)]`, matching seven other command functions, is now in the working copy and clippy passes (27 Dec 2026). The test names were read from the source on 27 Dec 2026. This draft does not re-run them or record whether each was written before its code: the self-reviews and build-status say that, slice by slice.

## 06 §5 criteria

| # | Criterion | Evidence | Status | Gaps | Accepts |
| --- | --- | --- | --- | --- | --- |
| 1 | Returns, refund authorization and cash execution are separate, audited steps; refunds never exceed the refundable amount under concurrency | retail `tests/refunds.rs`: `pos14_a_manager_records_a_return_valued_at_the_prices_sold`, `pos14_returns_are_refused_for_bad_lines_unknown_sales_and_open_sales`, `pos15_a_refund_is_requested_approved_then_paid_out_and_cash_up_subtracts_it`, `pos15_a_rejected_refund_is_never_paid_and_frees_its_amount`, `pos15_a_payout_is_refused_when_the_till_holds_too_little_cash`, `pos15_concurrent_payouts_never_spend_the_same_cash_twice`, `pos15_concurrent_refund_requests_never_take_more_than_the_return_is_worth` (added 27 Dec 2026); schema backstop: infra/db `tests/return_tables.rs` `pos15_refunds_never_exceed_their_returns_value`; workflow `tests/refund_approval.rs`: `pos15_a_refund_request_opens_an_approval_another_manager_decides`, `r05_a_cashier_deciding_a_refund_is_refused_and_audited_against_the_approval`; retail `tests/tenders.rs`: `v25_cash_refunds_stay_capped_at_the_cash_a_sale_kept_across_partial_returns`, `v25_a_sale_paid_wholly_in_recorded_money_pays_no_cash_refund`; API `refunds.rs`: `pos14_pos15_a_return_then_a_refund_requested_approved_and_paid_out`, `pos15_a_payout_the_till_cant_cover_is_refused_insufficient_cash`, `r08_another_organization_finds_no_sale_return_or_refund`. Staging: `refund-staging-run-2026-12-19.md` | Locally tested; staging run accepted 19 Dec 2026 as evidence that the workflow behaves correctly, **not** as release acceptance | Concurrent refund requests: `pos15_concurrent_refund_requests_never_take_more_than_the_return_is_worth` (27 Dec 2026, as `scanpay_app` against real PostgreSQL) sends five K10 requests at once against a K30 return. Exactly three are recorded and two refused `exceeds_refundable`, with three rows, three events and three success and two refusal audits; each key replays its outcome; a key reused with another amount is `idempotency_conflict`. It passed on its first run (evidence added after the code, like `pos07_*`). **Mutation check, 27 Dec 2026, in an isolated worktree:** with `FOR UPDATE` removed from the sale lock in `request_cash_refund`, it fails: racing requests pass the application check and the `within_return` trigger refuses the excess (`23514`, "refunds can't exceed what it is worth"), so the database backstop held. It also passes on `origin/main` (`f743854`). The till cash sufficiency release blocker was fixed (baebbaf) and retested on staging on 19 Dec 2026; closing it is Mwapsam's decision and is not yet recorded. N1 for POS cash refunds (decided 27 Dec 2026: a sole active member approves their own, audited as self-approved; workflow `tests/refund_approval.rs` `r7_a_sole_member_decides_their_own_refund_and_only_while_alone`) came after that run, is **on the working branch only, not in `origin/main`**, and is not on staging. Not independently reviewed | Finance |
| 2 | Cash-up records expected, counted and variance; variances and refunds approved per DEC-37 (R7) | retail `tests/till_sessions.rs`: `pos01_a_cashier_opens_a_session_with_a_float_and_closes_it_when_the_count_matches`, `dec37_a_count_with_a_variance_holds_the_session_in_counting`, `dec37_a_held_variance_is_published_for_approval_and_a_matching_count_is_not`, `r04_an_approved_variance_closes_the_session_with_the_count_it_approved`, `r10_only_the_opener_or_an_owner_or_manager_closes_a_session`; workflow `tests/variance_approval.rs`: `r07_an_owner_or_manager_decides_once_never_on_their_own_count`, `dec31_the_only_member_approves_their_own_count`, `dec37_a_matching_recount_ends_the_pending_request_so_it_cannot_be_approved`; `pos15_a_refund_is_requested_approved_then_paid_out_and_cash_up_subtracts_it`; `v25_a_till_session_does_not_close_while_a_partly_paid_sale_is_open`. Staging: G0 run steps 8 and 12 (`g0-staging-run-2026-12-19.md`) | Locally tested; variance approval on staging | DEC-37 is still **Open**. What is built is its safe default (no rounding; supervisor approval for every refund and variance). Accepting this row accepts the default, not a decision on DEC-37. Not independently reviewed | Finance + operations |
| 3 | Reports served from read models; data export works | retail `tests/reports.rs` (`pos17_*`, including the rebuild tests and `pos17_workers_counting_one_organization_at_once_do_not_fail_each_other`; `u6_reports_read_for_one_branch_or_for_all`; `dec31_reports_need_sale_read_and_r08_show_only_ones_own_organization`); retail `tests/export.rs` (`pos18_*`, `r09_an_export_is_audited_before_its_first_row_with_who_what_and_period`, `r08_an_export_holds_only_its_own_organization`, `dec31_owner_manager_and_finance_export_and_a_viewer_or_cashier_does_not`); API `reports.rs` and `exports.rs` (`pos17_*`, `pos18_*`, `dec31_*`) | Locally tested | **No staging run of reports or exports is on file.** Needs one: sales, products, cashiers and branch reports for a real day, and each export downloaded and opened. Not independently reviewed | Product owner |
| 4 | Split tenders and recorded external tenders enabled only if V25 decided; customers only if V24 decided | V25 decided 23 Dec 2026; `POS_RECORDED_TENDERS` off by default (`apps/api/src/config.rs` `v25_recorded_and_split_tenders_are_off_unless_switched_on`; retail `tests/tenders.rs` `v25_*`, including `v25_with_the_setting_off_the_whole_cash_tender_works_as_before`). V24 decided 24 Dec 2026 (owner and shape); commerce `tests/customers.rs` `v24_*`, retail `tests/sale_customer.rs` `v24_*`, API `customers.rs` | Locally tested | **The configuration record doesn't exist yet:** a short note per environment saying whether `POS_RECORDED_TENDERS` is on, who decided and when. **V24's legal basis for customer data is still Open** (a pilot-entry item). Customer records are built and reachable, so the product owner should say whether this row can be accepted before it is decided | Product owner |
| 5 | Restore drill of a merchant's data passed | None | **Not started** | Needs backups and point-in-time recovery on the confirmed host (a G0 item; the host is decided, ADR-008, 28 Dec 2026), a restore runbook (written 28 Dec 2026, not yet rehearsed: `docs/runbooks/backup-and-restore.md`), and a drill record. 06 §3 also makes a tested restore a pilot entry condition | Operations lead |
| 6 | Independent engineering and security review of the shared-domain specification (04 §8.0) and the transaction primitives (05 §4), with the CR-1 to CR-11 check; every finding resolved and verified | None | **Not started** | Needs a reviewer other than Mwapsam and Claude. Until then, condition 5 rests on an owner review only | Product owner, on the reviewer's record |
| 7 | Independent PostgreSQL and security review of every migration in the solo-migration register and of ADR-017; every finding resolved and verified | `solo-migration-register.md`: 91 migrations listed, each with an approved self-review, none independently reviewed (92 files in `migrations/` on 27 Dec 2026) | **Not started** | Needs an independent reviewer. Ends the solo-development rule (06 §2A condition 8), which expires at G1 at the latest: if this criterion is rewritten, 06 must say what replaces it | Product owner, on the reviewer's report |

## Phase 2 traceability

| Requirement (01) | Tests | Evidence level |
| --- | --- | --- |
| POS-13 inventory and barcode lookup | retail `tests/stock.rs` `pos13_*` (including `pos13_two_tills_selling_the_same_products_at_once_never_lose_a_unit_or_deadlock`), `dec31_only_an_owner_or_manager_changes_stock_and_a_cashier_reads_no_history`, `r08_another_organizations_product_is_unknown`; API `stock.rs` `pos13_*`, `r08_*`, `dec31_*`; `offline_sales.rs` for offline stock; barcode lookup: retail `tests/products.rs` `pos13_a_barcode_finds_its_one_product`, `a_taken_sku_or_barcode_is_refused_and_the_refusal_is_stored` | Locally tested |
| POS-14 returns reference the sale and its lines; never a refund by themselves | `pos14_*`, `dec31_only_an_owner_or_manager_records_a_return_and_only_in_their_organization`, `pos13_a_return_restocks_only_the_lines_its_recorder_says` | Locally tested; staging 19 Dec 2026 |
| POS-15 cash refund capped by the return, under lock, idempotent | Criterion 1 | Locally tested; staging 19 Dec 2026 |
| POS-16 cash-up and variance approval | Criterion 2 | Locally tested; staging (G0 run) |
| POS-17 reports from read models | Criterion 3 | Locally tested |
| POS-18 export | Criterion 3 | Locally tested |
| POS-19 split and recorded tenders behind `POS_RECORDED_TENDERS` | Criterion 4 | Locally tested |
| POS-20 partial allocations stay open | `pos20_a_sale_stays_open_until_its_tenders_cover_it_and_the_last_one_completes_it`, `v25_a_cash_only_partial_sale_is_abandoned_with_its_cash_handed_back`, `v25_a_sale_with_a_recorded_tender_is_never_silently_abandoned`, `v25_concurrent_tenders_cannot_overpay_or_complete_the_sale_twice` | Locally tested |
| Customers (V24) | Criterion 4 | Locally tested |

## What is missing, by kind

**Missing functionality** (code that doesn't exist):
- None for criteria 1–4, as far as this review found. Each behaviour the criteria name is built and has tests.
- Criteria 5–7 aren't code: a drill and two reviews.
- Option B of the V24 decision pack (a switch for customer records) would be new code, if chosen.

**Missing evidence** (the behaviour exists, the proof doesn't):
- Criterion 3: no staging run of reports or exports.
- Criterion 4: `POS_RECORDED_TENDERS` is decided `true` for staging (Mwapsam, 2 Jan 2027; configuration record in `staging-verification-checklist.md` section C), but not yet set on the host and V5 has not been run there.
- Criterion 5: restore runbook written (28 Dec 2026), not built or rehearsed; no drill record.
- Criteria 6–7: no review records.
- Every row: no "test report" artifact as such. The evidence is test names plus a CI run. A green CI run on the commit being accepted, with the `test-report` artifact, should be linked.

**Needs staging verification:**
- Reports (sales, products, cashiers, by branch) for a real Lusaka day, and a rebuild.
- Each export downloaded and opened.
- The N1 self-approved refund in a one-member organization.
- A refund approved by a Manager rather than the Owner (gap 5 of the 19 Dec run).
- The restore drill (needs backups first).
- Each run must be on a build from `origin/main` and name its commit.

**Needs Mwapsam's decision** (not evidence):
- Closing the till cash sufficiency blocker.
- DEC-37 (decision pack `docs/decisions/2026-12-27-DEC-37-till-cash-rules-options.md`).
- V24's legal basis (`docs/decisions/2026-12-27-V24-customer-data-legal-basis-options.md`).
- How criteria 6–7 are met.

## Work left, in order

1. **G0 first.** G1 depends on it (06 §3).
2. **Mwapsam's decisions:** close the till cash sufficiency blocker; say whether criterion 4 can be accepted while V24's legal basis is Open; decide how criteria 6 and 7 are met (an independent reviewer, or a rewritten gate that says what replaces them).
3. **Engineering:** a pull request with green CI (the clippy fix is in the working copy); staging runs of reports, exports, the N1 self-approval and a Manager approval (criteria 1 and 3); the `POS_RECORDED_TENDERS` configuration record (criterion 4).
4. **After the host is confirmed:** the restore runbook and drill (criterion 5).
5. **Owners' acceptance** of each row.
