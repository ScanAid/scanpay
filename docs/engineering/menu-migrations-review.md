# Review of the two menu migrations

Template B of [independent-review-templates.md](independent-review-templates.md), for Task 2 of the [first week's backend tasks](backend-tasks-week-1.md).

- **Reviewer:** Claude, 1 Jan 2027, asked for by Mwapsam.
- **This is not the independent review.** Claude drafted both migrations, and the rule wants an engineer who didn't write them ([06 §2A, condition 8](<../Scanpay 06 — Implementation Plan.md>)). It is a second look with new attempts to break the rules, to make that engineer's review quicker. The register's "Independent review" column stays Pending.
- **Commit reviewed:** both files as they are on `53594c4`. **PostgreSQL:** 18.7, not the 17 that CI and the servers use.
- **Recommendation:** no reason found to hold them back. Three Low findings, for the independent reviewer and Mwapsam to weigh.

## Log

| Migration | Items 1–18 checked | Statements tried | Findings | Result |
| --- | --- | --- | --- | --- |
| `20261231000000` the Restaurant menu | 1–9, 11–13, 15, 16, 18. Not 10 (no CI run seen here) or 14 (no staging copy; the upgrade test uses invented rows). 17 doesn't apply: no view | 20, below | F1, F2, F3 | No blocker |
| `20261231000001` a line keeps a retired modifier | As above; no grant, table or lock on a table | Its two tests read; they cover another price, name, line and a fresh choice | None | No blocker |

## What was tried, as `scanpay_app` acting as `retail_producer`

Refused, as they should be: editing or deleting a stored answer; bringing back or renaming a retired group; writing another organization's group; putting a dish in another organization's group; changing an option's price; rewording a question; changing a quantity while dropping or swapping the answer; an answer at a made-up price; taking a dish off for yesterday. Another organization's answers read as no rows. Changing a quantity and keeping the answer works.

## Findings

| # | Severity | What the database lets through | What stops it today | Suggested fix |
| --- | --- | --- | --- | --- |
| F1 | Low | **A bill can disagree with its order about answers that cost nothing.** The bill checks prices only, so a K 0 answer ("Medium") can be left out, or swapped for another K 0 one ("Rare"), and the bill is accepted. The same is true of free extras, from before these migrations | `produce_bill` copies both straight from the order in one statement, and is the only writer | At commit, compare the bill line's answers and extras with the order's latest record |
| F2 | Low | **Choosing answers again may pick an option the menu has retired**, if the line had it already. The second migration closed the same gap for extras, which must be active when chosen again | The command takes only options the menu offers now (`option_not_found`) | Allow a kept answer on a quantity or extras change only |
| F3 | Low | **A dish can be taken off in a branch that isn't the organization's.** No key crosses schemas, so the database can't know | The command checks the branch (`branch_not_found`). The self-review says so (item 1) | None: this is the design's rule |

F1 and F2 each need a new migration if wanted; both files are approved and are not edited.

## The points asked about

- **The replaced functions, for a line with no answers: the same as before.** Each adds the record's answers to a sum or a comparison, and both are zero or equal when there are none. `v33_the_menu_migration_leaves_running_orders_and_bills_as_they_were` finishes an order and a bill begun before the migration.
- **A question added while a waiter adds that dish: handled.** Menu changes and order lines take the organization's menu lock, so the line is either taken first or refused `choice_required`. `v33_a_question_added_while_dishes_are_ordered_is_a_refusal_not_a_failure` runs both at once.
- **The locks on `retail.products`.** Confirmed by reading `pg_locks`: the two new foreign keys take `SHARE ROW EXCLUSIVE` until the migration commits. Creating or changing a product waits. Selling does not: it only takes row locks on products. Restaurant's order lines are locked completely (`ACCESS EXCLUSIVE`) for the same moment, so run it when restaurants are quiet, as the deploy runbook says.

## Left for the independent reviewer

Items 10 and 14, PostgreSQL 17, and their own judgement of F1 to F3.
