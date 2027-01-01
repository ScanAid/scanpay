# Backend tasks, first week

- **For:** the second engineer, working on the backend.
- **Assigned by:** Mwapsam (product owner), who also reviews your pull requests.
- **Status:** Proposed, 31 Dec 2026. Checked against the code at commit `e6e976a`.
- **Length:** seven working days. The day counts are estimates. If time runs short, keep the order and drop from the end.

By the end of the week the menu work is reviewed and can be merged, a cashier can see their own sales on a shared till, and the database part of split payments is ready for approval.

| # | Task | Days | Finished when |
| --- | --- | --- | --- |
| 1 | Get it running, and fix the README | 1 | All tests pass on your machine; README merged |
| 2 | Review the two menu migrations | 1–2 | Your review is on the pull request |
| 3 | A cashier sees their own sales on a shared till | 1 | Merged with green CI |
| 4 | Database tables for split payments (M2) | 3 | Pull request open, tests green, waiting for approval |

**Task 2 matters most:** those migrations can't be merged, or reach staging, until you have approved them.

## Where it stands, 1 Jan 2027

Done by Claude at Mwapsam's request, in the working copy or on the branch `week1/own-sales-and-bill-shares`. Nothing is merged, and CI has not been checked here.

| # | State |
| --- | --- |
| 1 | README written (UTF-8). The guide's walk-through was done on Linux, and two faults in it fixed: it only had Windows commands, and `.env.example` stopped the API starting. Docker isn't on that laptop, so `docker compose up -d` itself was not tried; PostgreSQL 18 was used with the same role script |
| 2 | [A review, not the independent one](menu-migrations-review.md): Claude drafted both migrations. Three Low findings, no blocker. **Still needs an engineer who didn't write them** |
| 3 | Built. The rule on shared tills and reprints was then decided (below) |
| 4 | Built and approved, with its commands and two follow-up migrations |
| Early | Restaurant [measured](performance-baseline.md) as a laptop figure; [`GET /v1/stock` proposed](../decisions/2027-01-01-stock-levels-contract-proposal.md) decided by Mwapsam and built with stock per branch |

## Before you start

Read these, in this order:

1. [CLAUDE.md](../../CLAUDE.md): the rules, the layout and the financial invariants. They apply to people as well as AI tools.
2. [Engineering philosophy](../ENGINEERING_PHILOSOPHY.md): the first part, up to "Evidence-driven development".
3. [Build status](build-status.md): what is built. Use it for reference; it is long.

Rules that catch people out:

- **Test first.** Write the test, see it fail, then write the code.
- **Never edit an approved migration.** A fix is a new migration.
- **Don't settle an Open decision in code.** Ask Mwapsam.
- **No direct pushes to `main`.** Work on a branch and open a pull request.
- **AI tools may prepare changes, but you commit and push them yourself.**
- **Never put secrets, PINs, codes, names or phone numbers in logs, commits or pull requests.**

Nothing here needs access to staging or its secrets.

## Task 1: get it running, and fix the README

`README.md` holds only the project's name, so a new engineer has nowhere to start.

**Do**

1. Set up your machine from [.env.example](../../.env.example), the [database roles runbook](../runbooks/database-roles.md) and [Testing the API by hand](../api/README.md). You need Rust, Docker and PostgreSQL 17 (started by `docker compose up -d`).
2. Check that `SCANPAY_TEST_ADMIN_URL` in your `.env` has your own database password, because the PostgreSQL tests need it. Then run what CI runs:
   ```sh
   cargo fmt --all --check
   cargo clippy --workspace --all-targets -- -D warnings
   cargo test --workspace
   ```
3. Do the walk-through in "Testing the API by hand", from sign-in to choosing an organization.
4. Write the README from what you did: what ScanPay is, what to install, how to start it, how to run the tests, and where the documents are. Link to the runbooks instead of copying them.

**Finished when**

- All three commands pass on your machine, and you have noted the test count and time taken in the pull request.
- The README is saved as UTF-8 (it is UTF-16 today) and is merged.
- Any step in the existing guides that was wrong or missing is corrected in the same pull request.

## Task 2: review the two menu migrations

Every migration needs an approving review from an engineer who didn't write it ([06 §2A, condition 8](<../Scanpay 06 — Implementation Plan.md>)). Until now there was one engineer, so a temporary rule applied. Mwapsam has approved both of these; neither has had an independent review.

| Migration | What it does |
| --- | --- |
| [20261231000000](../../migrations/20261231000000_retail_restaurant_menu.sql) | The Restaurant menu: groups, kitchen or bar, questions the waiter must ask, off today. Eight new tables, and five existing functions replaced |
| [20261231000001](../../migrations/20261231000001_retail_restaurant_kept_modifiers.sql) | Lets a line keep an extra that has since been retired, when its quantity or answers change |

**Do**

1. Read the [design](../decisions/2026-12-31-restaurant-menu-guest-ordering-migration-design.md) (M1 and "Six points checked"), then each migration's entry in the [self-review](migration-self-review.md).
2. Check each against the 18 items in the [migration inventory](migration-inventory-2026-12-27.md#checklist-for-each-migration-reviewer).
3. As `scanpay_app`, on a local database, try to break the rules: edit a stored answer, bring back a retired group, write another organization's row.
4. Give extra attention to:
   - the five replaced functions: does a line with no answers behave exactly as before?
   - item 8 of the first self-review: a question added to a dish while a waiter is adding that dish. The migration left this for the commands to handle. Confirm that [restaurant_menu.rs](../../crates/domains/retail/src/db/restaurant_menu.rs) and [restaurant_order.rs](../../crates/domains/retail/src/db/restaurant_order.rs) do, and that a test proves it;
   - the locks the first migration takes on `retail.products`.

**Finished when**

- Your review on the pull request says approve or request changes, and lists what you checked and tried.
- Each problem has a severity and an example that shows it. A fault is fixed in a new migration, because both files are already approved.

Say so plainly if part of this is outside your experience. A partial review that names its limits is more use than a full approval that doesn't.

## Task 3: a cashier sees their own sales on a shared till

> **Changed by Mwapsam, 1 Jan 2027:** only the cashier who opened a till session sells on it, and reprints are not widened. Reading one's own sales was built as below; such a sale now comes only from an accepted offline sale.

Several cashiers may sell on one till session (one drawer). Today a Cashier at a till sees only the sales of sessions **they opened**, so someone selling on a colleague's drawer can't find the sale they just made. The [27 Dec decisions](../decisions/2026-12-27-android-design-alignment.md) (slice 2c) say they should. No migration should be needed: a sale already stores who made it.

**Do**

1. Widen `sale.read_own` for `GET /v1/sales` and `GET /v1/sales/{id}`: sales from sessions the cashier opened, as now, **plus** sales they made on someone else's.
2. Add `?mine=true` to `GET /v1/sales`: only the sales the caller made.
3. Apply the same rule to `GET /v1/receipts/{number}`, which is read "as a sale is" (05 §2).
4. Ask Mwapsam before widening **reprints**. The decision doesn't mention them.

Start in [sale.rs](../../crates/domains/retail/src/db/sale.rs) (`read_sale`, `list_sales`), [receipt.rs](../../crates/domains/retail/src/db/receipt.rs) and [the sales handlers](../../apps/api/src/sales.rs).

**Tests to write first**

- Cashier B sells on A's drawer: B sees that sale and its receipt, but not A's other sales.
- A, who opened the drawer, still sees every sale on it.
- `mine=true` gives only the caller's sales, across pages and together with the other filters.
- Someone with `sale.read` still sees everything without `mine`.
- Another organization's sale is never found.

**Finished when**

- The tests, clippy and fmt pass.
- [openapi.yaml](../api/openapi.yaml), 05 §2, [design-coverage.md](../api/design-coverage.md) and [build-status.md](build-status.md) match the code.
- Restaurant and Transit are unchanged, with their suites passing.

## Task 4: database tables for split payments (M2)

Restaurant is the current priority, and this is its next backend step. Today a bill is split into fixed parts before anyone pays, so guests can't share a dish or split again after someone has paid. M2 moves the split from the bill to its payments.

The design is **approved**: section M2 and points 3, 4 and 6 of ["Six points checked"](../decisions/2026-12-31-restaurant-menu-guest-ordering-migration-design.md). Items marked **New** or Proposed there still need Mwapsam's agreement.

**Decided by Mwapsam, 31 Dec 2026:** a split is paid by card or mobile money only, so shares are exact to the ngwee and nothing is rounded to whole kwacha. Cash can still pay a whole bill in one payment. ScanPay starts none of these payments: the customer pays on the restaurant's own card machine or mobile money, and staff record it (`recorded_external`, V25).

**In scope:** one migration, `<timestamp>_retail_restaurant_bill_shares.sql`, dated after `20261231000001`, and its database tests.

**Out of scope:** commands, endpoints, guest ordering (M3), and anything that starts a payment.

**Tests to write first,** against real PostgreSQL as the API's own role:

- Held plus paid shares can never pass the bill's total, nor the parts of one dish pass its price.
- Two connections pay the last share at once: only one succeeds.
- K 100.01 split three ways is 33.33, 33.33 and 33.35. The tax parts add up to the bill's tax, and none is negative.
- A share is paid at most once, by a payment for exactly its amount.
- Cash is refused for anything less than the whole bill, and accepted for the whole bill in one payment.
- A released share can't be paid, and what it held is owed again.
- A paid bill's paid shares equal its total, and none is still held.
- Another organization's rows can't be read or written.
- Bills already split the old way can still be finished, and no table a Retail shop uses changes.

[restaurant_menu_tables.rs](../../crates/infra/db/tests/restaurant_menu_tables.rs) is a good model for the tests, including the check that Retail is untouched. After adding a migration, run `touch crates/infra/db/src/lib.rs` so the build picks it up.

**Finished when**

- A pull request is open with the migration, its tests, a completed entry in the [self-review](migration-self-review.md), the [deploy-order](../runbooks/deploy-order.md) note and the matching change to 04 §8.4.
- CI is green. Mwapsam then reviews it. **It isn't merged without Mwapsam's explicit approval.**

If you find the design is wrong or unclear, stop and raise it. That is a good result for this task.

## If you finish early, or are waiting

Take these in order:

1. **Measure the Restaurant flow.** The load tool ([apps/loadgen](../../apps/loadgen)) covers Retail sales only, so nothing supports a claim about Restaurant's speed. Add order, kitchen ticket, bill and payment, and run it locally. Add the result to the [performance baseline](performance-baseline.md), named as a laptop figure.
2. **Propose `GET /v1/stock`** (slice 2e). Write the contract only, for Mwapsam's agreement. Stock is one level per business today and will become one per branch (slice 3), so the shape must allow for that.

## Each day

Send Mwapsam three lines: what is finished and how you know, what is next, and what is blocking you. Ask about an unclear business rule the same day; don't guess.

A pull request says which of these is shown and which isn't yet: secure, tested, recoverable, understandable, demonstrably reliable.
