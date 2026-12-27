# Migration inventory for the pending pull request, 27 Dec 2026

The 38 migrations on `phase0/role-lock-adr-017-ci` that are not in `origin/main` (checked with `git diff --name-only origin/main HEAD -- migrations` on 27 Dec 2026). Drafted by Claude from `solo-migration-register.md`, `migration-self-review.md` and `docs/runbooks/deploy-order.md`. It approves nothing: under 06 §2A condition 8, each migration merges only with Mwapsam's approval, its self-review, green CI on the pull request, and its register row. The independent review is a G1 criterion and is pending for all of them.

## Summary

- **38 of 38** have a self-review recorded as approved by Mwapsam (25–27 Dec 2026). `20261227000009`–`0011` read "awaiting approval" when this inventory was first drafted; during the same afternoon their register rows and self-reviews were updated, outside the session that drafted this file, to "Approved by Mwapsam 27 Dec 2026, on their instruction to Claude in that session". Mwapsam should confirm that record. Each self-review's item 10 (CI green on the pull request) is open, because there is no pull request yet.
- **8 need the worker stopped before `migrate`** (deploy-order). They are marked **Stop** below.
- **0 independently reviewed.**
- Local checks on the working copy, 27 Dec 2026: `cargo fmt --check` and `cargo clippy --workspace --all-targets -- -D warnings` pass, with the one-line `allow` in `transit_trip.rs`. `cargo test --workspace` against PostgreSQL 17 with the real roles: 142 test binaries, 1,453 passed, 0 failed, 0 ignored. CI on the pull request must confirm.

## Inventory

| # | Migration | What it does (register, shortened) | Approved | Deploy | Item 10 | Independent review |
| --- | --- | --- | --- | --- | --- | --- |
| 1 | `20261224000007_commerce_customer_view.sql` | commerce: `customer_v1` contract view for retail (id, name, status only; never phone or note; Phase 2; V24 naming a customer on a sale) | 25 Dec 2026 | Normal | Open | Pending |
| 2 | `20261224000008_retail_sale_customer.sql` | retail: `pos_sales.customer_ref` (nullable, set once at creation, never updatable) and an index by customer (Phase 2; V24; no backfill) | 25 Dec 2026 | Normal | Open | Pending |
| 3 | `20261225000000_organization_tax_permissions.sql` | organization: permissions `tax.manage` (Owner) and `tax.read` (Owner, Manager, Finance) as reference data (Phase 2; V23 decided) | 25 Dec 2026 | Normal | Open | Pending |
| 4 | `20261225000001_retail_tax_rates.sql` | retail: `tax_rates` (insert-only) and `pos_sales.tax_rate_bp` and `tax_minor` (set once at creation, CHECK proves the half-up split; Phase 2 | 25 Dec 2026 | Normal | Open | Pending |
| 5 | `20261225000002_retail_report_tax.sql` | retail: report totals keep the tax part (four columns on `daily_member_totals`, two CHECKs, UPDATE on those columns; Phase 2; V23; no backfi | 25 Dec 2026 | Normal | Open | Pending |
| 6 | `20261225000003_organization_report_rebuild_permission.sql` | organization: permission `report.rebuild` (Owner) as reference data (Phase 2; POS-17) | 25 Dec 2026 | Normal | Open | Pending |
| 7 | `20261225000004_retail_report_counted.sql` | retail: `report_counted`, insert-only marks of what the report totals count, so a one-day rebuild and the worker never count one sale twice  | 25 Dec 2026 | **Stop** | Open | Pending |
| 8 | `20261226000000_retail_offline_sales.sql` | retail: `offline_sales`, insert-only link from a sale a device made offline to its provisional receipt reference (Phase 3; POS-21, POS-23; V | 26 Dec 2026 | Normal | Open | Pending |
| 9 | `20261226000001_organization_sync_review_permission.sql` | organization: permission `sync.review` (Owner, Manager) as reference data (Phase 3; POS-22) | 26 Dec 2026 | Normal | Open | Pending |
| 10 | `20261226000002_retail_held_sales.sql` | retail: `held_sales`, the review queue for offline sales, and `offline_sales.flags` (Phase 3; POS-22; V17; no backfill) | 26 Dec 2026 | Normal | Open | Pending |
| 11 | `20261226000003_organization_owner_ending_requests.sql` | organization: `role_change_requests` takes the kinds `suspend` and `remove` of an Owner (TEAM-05, decided by Mwapsam 25 Dec 2026; no backfil | 26 Dec 2026 | **Stop** | Open | Pending |
| 12 | `20261226000004_shared_step_up_member_status.sql` | shared: `step_up_results` takes the action `change_member_status` (TEAM-05; no backfill) | 26 Dec 2026 | Normal | Open | Pending |
| 13 | `20261226000005_retail_offline_sale_collisions_and_stock_skips.sql` | retail: `held_sales` reasons gain `sale_exists`; new insert-only `stock_skips` (offline sale made before the latest opening count; no backfi | 26 Dec 2026 | Normal | Open | Pending |
| 14 | `20261226000006_workflow_approval_ends_membership.sql` | workflow: `approval_requests.ends_membership` (a suspension or removal is never decided by its subject, even with two Owners; no backfill) | 26 Dec 2026 | **Stop** | Open | Pending |
| 15 | `20261226000007_retail_held_sale_resolution.sql` | retail: `held_sales.resolution` and `resolved_sale_id` (how a `sale_exists` hold is resolved: duplicate, reconciled or a new sale id; no bac | 26 Dec 2026 | Normal | Open | Pending |
| 16 | `20261226000008_retail_stock_count_unclear.sql` | retail: `stock_count_unclear` held reason and flag, and `stock_skips.decided_by_user_id` (an offline sale a stock count may cover is held; t | 26 Dec 2026 | Normal | Open | Pending |
| 17 | `20261226000009_organization_product_setting.sql` | organization: `business_settings` (the product an organization runs, set once when it is founded) and the view `organization_product_v1` for | 26 Dec 2026 | **Stop** | Open | Pending |
| 18 | `20261226000010_organization_table_permission.sql` | organization: the `table.manage` permission (Owner, Manager) for Restaurant tables; reference data, no table | 26 Dec 2026 | Normal | Open | Pending |
| 19 | `20261226000011_retail_restaurant_tables.sql` | retail: `restaurant_tables` (a named place in a branch; active names unique per branch ignoring case; closing is final; never deleted or mov | 26 Dec 2026 | Normal | Open | Pending |
| 20 | `20261226000012_retail_restaurant_orders.sql` | retail: `restaurant_orders` and append-only `restaurant_order_lines` (an open order at a till, one open order per table, call number per til | 26 Dec 2026 | Normal | Open | Pending |
| 21 | `20261226000013_retail_restaurant_bills.sql` | retail: `restaurant_bills`, frozen `restaurant_bill_lines`, `restaurant_bill_tenders`; orders gain `billed` and `closed` with a transition t | 26 Dec 2026 | Normal | Open | Pending |
| 22 | `20261226000014_retail_restaurant_bill_splits.sql` | retail: split bills: `restaurant_bills` gains `split_id`, `split_kind`, `part_no`, `part_count`; the one-live-bill index becomes one live wh | 26 Dec 2026 | Normal | Open | Pending |
| 23 | `20261226000015_retail_restaurant_modifiers.sql` | retail: Restaurant modifiers: `restaurant_modifiers` (the organization list; retired is final), `restaurant_order_line_modifiers` (on a line | 26 Dec 2026 | Normal | Open | Pending |
| 24 | `20261226000016_retail_restaurant_kitchen_tickets.sql` | retail: Restaurant kitchen tickets: `restaurant_kitchen_tickets` (numbered per order, fed per branch in commit order) and `restaurant_kitche | 27 Dec 2026 | Normal | Open | Pending |
| 25 | `20261226000017_retail_report_bills.sql` | retail: Restaurant bills in the report totals: `report_counted` kind check allows `bill`; partial index `restaurant_bills_paid` (paid bills  | 27 Dec 2026 | **Stop** | Open | Pending |
| 26 | `20261226000018_retail_restaurant_bill_reprints.sql` | retail: Restaurant bill reprints: `restaurant_bill_reprints` (append-only, numbered per bill, paid bills only; trigger `reprints_continue`); | 27 Dec 2026 | Normal | Open | Pending |
| 27 | `20261227000000_retail_restaurant_kitchen_cancel_tickets.sql` | retail: Restaurant cancel tickets: `restaurant_kitchen_tickets.kind` (`send` default, `cancel`) and `cancel_reason`, one cancel an order; th | 27 Dec 2026 | Normal | Open | Pending |
| 28 | `20261227000001_organization_transit_permission.sql` | organization: the `transit.manage` permission (Owner, Manager) for Transit routes; reference data, no table | 27 Dec 2026 | Normal | Open | Pending |
| 29 | `20261227000002_retail_transit_routes.sql` | retail: Transit routes: `transit_routes` (organization-wide, active or retired, final) and `transit_route_stops` (2 to 50, fixed at creation | 27 Dec 2026 | Normal | Open | Pending |
| 30 | `20261227000003_retail_transit_fares.sql` | retail: Transit fares: `transit_fares` (start-dated rows per forward stop pair on an active route, never backdated; a scheduled one cancella | 27 Dec 2026 | Normal | Open | Pending |
| 31 | `20261227000004_retail_transit_trips.sql` | retail: Transit trips: `transit_trips` (a route's scheduled departure with 1 to 200 seats, one per route and time; scheduled, then departed  | 27 Dec 2026 | Normal | Open | Pending |
| 32 | `20261227000005_retail_transit_tickets.sql` | retail: Transit tickets: `transit_ticket_sales`, `transit_tickets` and `transit_ticket_tenders` (an open sale holding its trip's seats at th | 27 Dec 2026 | Normal | Open | Pending |
| 33 | `20261227000006_retail_transit_ticket_refunds.sql` | retail: Transit ticket refunds: `transit_ticket_refunds` (one a ticket, rejected ones aside; for a valid ticket before departure, at most it | 27 Dec 2026 | **Stop** | Open | Pending |
| 34 | `20261227000007_workflow_ticket_refund_approvals.sql` | workflow: the `ticket_refund` approval kind (the kind check replaced in place); no table, no backfill | 27 Dec 2026 | **Stop** | Open | Pending |
| 35 | `20261227000008_retail_transit_report_totals.sql` | retail: Transit in the report totals: `report_counted` kind check allows `ticket_sale` and `ticket_refund`; partial indexes `transit_ticket_ | 27 Dec 2026 | **Stop** | Open | Pending |
| 36 | `20261227000009_retail_transit_ticket_reprints.sql` | retail: Transit receipt reprints: `transit_ticket_sale_reprints` (insert-only, numbered per paid sale); no backfill | 27 Dec 2026 | Normal | Open | Pending |
| 37 | `20261227000010_retail_transit_numbered_seats.sql` | retail: numbered seats: `transit_trips.numbered_seats`, `transit_tickets.seat_no`, index `transit_tickets_one_seat`, trigger `seat_fits`; no | 27 Dec 2026 | Normal | Open | Pending |
| 38 | `20261227000011_retail_transit_offline_ticket_sales.sql` | retail: offline ticket sales: `transit_offline_ticket_sales`, `transit_held_ticket_sales`; `transit_tickets.fare_id` nullable; ticket trigge | 27 Dec 2026 | Normal | Open | Pending |

## Checklist for each migration (reviewer)

Items 1–10 are the self-review checklist (`migration-self-review.md`). Items 11–18 are what the independent PostgreSQL and security review (G1 criterion 7) adds. Record findings in `independent-review-templates.md`, template B.

| # | Check | How |
| --- | --- | --- |
| 1 | One domain; no cross-schema foreign keys | File name and every object's schema |
| 2 | Refuses to run unless `current_user` is `scanpay_owner`; objects owned by it | Guard at the top; `adr017_*` tests |
| 3 | No role created; grants only within ADR-017's layout | Every `GRANT` and `REVOKE` |
| 4 | New tenant tables: `organization_id`, RLS enabled and forced, policy on `app.organization_id` | `retail_tables.rs` and the per-table schema tests |
| 5 | Append-only tables grant no UPDATE or DELETE | Grants; the "never edited or deleted" tests |
| 6 | A test demanded it, run under the real roles | The self-review's item 6 says whether it was seen failing |
| 7 | Nothing built on an Open decision except its safe default | Compare with build-status Open list |
| 8 | Forward-only; no merged migration edited | `git diff origin/main -- migrations` shows only additions |
| 9 | 04 (and 05) describe it | Matching section |
| 10 | CI green on the pull request | The PR's checks |
| 11 | `SECURITY DEFINER` functions: fixed `search_path`, `REVOKE ALL FROM PUBLIC`, owner is the intended role | Each `CREATE FUNCTION` |
| 12 | Triggers enforce the state machine and can't be bypassed by the runtime roles | Run the adversarial statement as `scanpay_app` and `scanpay_worker` |
| 13 | `ALTER TABLE ... NO FORCE ROW LEVEL SECURITY` (used by backfills) is restored in the same migration | Search for `NO FORCE` |
| 14 | Backfills are correct on a database with existing rows (test databases start empty) | Run against a copy of staging data |
| 15 | Locks taken by the migration are acceptable on a live table (`ALTER TABLE` on large tables, index builds) | Lock level of each statement; `CONCURRENTLY` where needed |
| 16 | CHECK constraints replaced in place (`kind` checks) accept every existing row | Query existing values before and after |
| 17 | Contract views expose no column beyond what the consumer needs (no phone or note in `customer_v1`) | View definition |
| 18 | Deploy-order entry exists where an old worker or API would misbehave | `docs/runbooks/deploy-order.md` |
