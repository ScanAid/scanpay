# Deploy order when a migration changes what the worker writes

**Status: a requirement, not a rehearsed procedure.** Rehearsing it on staging is G1 evidence still to be collected (06 §4). Until then treat the steps as the rule and the rehearsal as owed.

## Hold: the Android app first (Mwapsam, 1 Jan 2027)

`expected_cash_minor` and `variance_minor` are `null` for a cashier until the till session closes. An app that requires the expected cash can't let a cashier into an open till. **Merge pull request 34 only when the Android app accepts `null` there, checked against this backend:** every staging deploy after the merge includes it, whatever else it carries. Before that deploy, tell every business with more than one branch, closed ones included, that their stock numbers are blank until each branch counts again (`20270102000000`, below).

## Why

The API and the worker refuse to start on a schema that is *behind* their build, but a binary built *before* a migration keeps running against a schema that is *ahead* of it (the database is "newer than the build", which is only warned about). Most migrations are harmless for an old binary. A migration that adds a rule the old code does not know about is not.

## `20261225000004` (retail `report_counted`) is one of those

The report totals are written by two things that must take turns: the worker's counting of each sale, return and refund, and an Owner's rebuild of one day. Both now take the organization's lock and mark what they count. A worker built before this migration does neither. If it is still delivering events when a rebuild runs, it can count a sale the rebuild has already counted, and the reports overstate sales until that day is rebuilt again.

## `20261226000003` (organization `suspend` and `remove` requests) is another

An Owner's suspension or removal is a `role_change_requests` row of kind `suspend` or `remove`, applied by the worker when workflow's approval is decided. A worker built before this migration only knows `role_change` and `invitation`, so it would treat an approved ending as a role change from Owner to Owner. The membership history rejects that, the event is retried, and after 10 attempts it is dead-lettered: the member stays active and the request stays pending, so every new request about that member is refused `role_change_pending` until the requester withdraws it.

## `20261226000006` (workflow `ends_membership`) is a third

A worker built before this migration opens a suspension or removal approval without `ends_membership`, so the member it is about could decide it when exactly two Owners remain (the exception meant only for a demotion). The same order applies, and do not ask to suspend or remove an Owner until no old worker runs.

## `20261226000009` (organization `business_settings`) is a fourth

The product an organization runs (POS-26) is stored by the worker when it delivers `organization.created` and makes the founder Owner. A worker built before this migration makes the Owner but stores no product, and the event is then delivered, so nothing writes the setting later. Every product check then fails closed: Retail's sales, tenders, voids, returns, refunds and offline sync, and every Restaurant command, answer `product_not_enabled` for that organization, and V30 (Open) gives no way to change a product. The migration's own backfill covers organizations that exist when it runs; a new worker that later delivers one of their founding events keeps the backfilled setting.

If an old worker did deliver a founding event after the migration, that organization has no `organization.business_settings` row. No repair command exists yet: a database administrator inserts the row with the product named in that `organization.created` event (`retail` when it names none), as the schema owner, and the deploy record says which organization and why.

## `20261226000017` (retail `report_counted` kind `bill`) is a fifth

A paid Restaurant bill reaches the report totals through its `restaurant_bill.completed` event. A worker built before this migration has no consumer for that event and publishes it as done, so the bill is never counted. Rebuild the day of any bill paid while an old worker ran (`POST /v1/reports/rebuild`), and the day of any bill paid before this deploy.

## `20261227000006`–`0007` (Transit ticket refunds) are a sixth

A ticket refund's approval is opened by the worker when it delivers `ticket_refund.requested`. A worker built before these migrations has no consumer for that event and publishes it as done, so no approval is opened: the refund stays `requested`, the ticket can't be validated (`ticket_refund_pending`) and no second refund can be asked for. No command withdraws a requested ticket refund yet, so nothing repairs it short of a database administrator's correction, recorded in the deploy record. The API built with these migrations is the only one that asks for ticket refunds, and step 4 starts it after the new workers.

## `20261227000008` (retail `report_counted` kinds `ticket_sale` and `ticket_refund`) is a seventh

A paid Transit ticket sale and a paid-out ticket refund reach the report totals through their `transit_ticket_sale.completed` and `ticket_refund.executed` events. A worker built before this migration has no consumer for them and publishes them as done, so they are never counted. Rebuild the day of any ticket sale paid or ticket refund paid out while an old worker ran (`POST /v1/reports/rebuild`), and the days of any paid before this deploy.

## `20261227000009`–`0011` (Transit reprints, numbered seats, offline ticket sales) need no stop

They add tables and columns an older API and worker never use, make `transit_tickets.fare_id` nullable (an older API always gives a fare) and replace three ticket triggers with versions that treat every online ticket exactly as before. Apply the migrations, then replace the APIs as usual. Until then an older API has no reprint, seat or sync routes.

## `20261227000000` (retail cancel tickets) needs no stop

It changes what the API writes, not the worker. An API built before it cancels an order without telling the kitchen (no cancel ticket) and writes sends without a kind, which the column's default makes sends. Nothing it writes is refused, so apply the migration, then replace the APIs as usual. An order cancelled by an old API during the change gets no cancel ticket; nothing repairs that afterwards.
## `20261228000001` (shared `founding_claims`) is an eighth

ScanPay now registers businesses: `POST /v1/organizations` writes `organization.created` **v2**, which names a founding claim and no founder, and the owner's acceptance writes `founding_claim.accepted` v1, which the worker turns into the founding Owner membership. A worker built before this change has no consumer for `founding_claim.accepted`, so it marks the event delivered and nothing makes the owner a member: the organization is left with no Owner, and the claim is already accepted, so the owner can't accept again. A new worker never redelivers a delivered event.

If that happens, no repair command exists yet: a database administrator resets that event for delivery (`published_at` and `attempts` cleared on its `shared.outbox_events` row, as the schema owner) once only new workers run, and the deploy record says which organization and why.

## `20261228000010` (shared connect references) changes what the API calls

This one concerns the API, not the worker. Slice 2b replaces `shared.enroll_device` with a version that takes the branch's connect reference, a name and a kind, and drops the old one. An API built before it answers `500` when a terminal tries to enroll, until the new API is running; every other request works. Codes issued before the migration are cancelled (they were 10 characters and can't match). Run the migration and start the new API close together, and don't ask anyone to connect a till in between.

## `20261231000000` (the Restaurant menu) needs no stop

Run it **before** starting an API with the menu commands: that API reads the new tables for every Restaurant order, bill and ticket, and answers `500` for them without it. It adds tables and one column an older API never uses, and the database fills that column itself. An older API and worker work as before on it, until a dish has a question to ask: from then an older API can't add that dish, or change a line that has an answer. So don't go back to an API from before the menu commands without first taking the questions off the dishes. It briefly holds writes to `retail.products` and the Restaurant order tables; run it when shops are quiet.

## `20261231000001` (a line keeps a retired modifier) needs no stop

It replaces one function and changes no table or row. Without it, changing the quantity of a Restaurant line that carries a modifier retired since answers `500`, whichever API runs. Run it with `20261231000000`.

## `20270101000000` and `20270101000001` (Restaurant bill shares) need no stop

Run both before the API that makes shares. `20270101000001` refuses to run once an equal share exists without its split, and that API needs its columns. `20270101000002` replaces one function and can run with them or later.

It adds two tables and an empty column on Restaurant's payments. **Run it before the API that makes shares:** that API reads the new tables whenever it shows a bill. An API and worker from before it work on it unchanged, and bills already split or part paid are finished as before. It briefly holds writes to Restaurant's bills and payments. That API also stops taking cash for part of a bill (decided 31 Dec 2026), so a bill part paid by card before the change is finished by card or mobile money; finish such bills first if the rest will be cash. Once an API that makes shares has run, an older API can't take a payment on a bill that has one (`500`, nothing wrong is stored): finish those bills before going back.

## `20270102000000` (stock per branch) needs the API stopped

**Stop the API as well as the workers.** An older API can't sell a tracked product on these tables: it answers `500`, and nothing wrong is stored. So for this one: stop the workers and the API, migrate, start the new workers, then the new API. The staging script does this by itself whenever a migration is waiting.

Before it, tell every business with more than one branch (closed ones count): its stock numbers go blank, and each branch counts its products again. A business that has only ever had one branch notices nothing. To find them:

```sql
SELECT organization_id, count(*) FROM shared.branches GROUP BY 1 HAVING count(*) > 1;
```

## `20270103000000` (the session an offline sale was made in) needs no stop

Run it **before** the API that takes `till_session_id` on an offline sale: that API reads the new column and answers `500` for held sales without it. An older API and worker work on it unchanged. It briefly locks the till sessions and the offline sale tables; run it when shops are quiet. Don't go back to an older API while sales that named a session still wait: it ignores the session and works out who made them from the clock again.

## `20270104000000` to `20270104000006` (shop details, held sales at the till, lost tills)

Run all seven **before** the new API: it can't issue a receipt, close a till or decide a held sale without them. **Stop every worker first:** an old worker would open a lost till's approval request without saying it needs a second check. An older API works on them unchanged.

Two things clients notice at once:

- **Deciding a held offline sale** (accept, reject, resolve; Retail and Transit) is refused `step_up_required` on a person's own phone until the app asks for a step-up first, and at a till needs the manager's PIN. Before this, a member's token was enough. A Manager's own sale now needs an Owner (`owner_required`).
- **Receipts issued before** show no TPIN, phone or address, for good (decided by Mwapsam 2 Jan 2027). Ask each Owner to fill in their branches' phone and address once it is live, or new receipts lack them too.

## `20270104000007` (guests order from their phones)

Run it **before** the new API: every kitchen ticket it reads uses these tables. An older API works on it unchanged. It briefly locks the order, ticket and bill share tables; run it when restaurants are closed.

Guests can order only once an Owner or Manager switches it on for a branch (`PUT /v1/restaurant/guest-settings`), so nothing changes for a venue until then. Don't go back to an older API while guests are ordering: it can't confirm their orders, and a till with one waiting can't close. Switch it off first and answer what waits.

## `20270104000008` (staff actions on Owners)

Run it before the new API and worker. Update the worker before any staff member uses it: an older worker has no consumer for `owner_action.approved`, so an approved suspension would stay `approved` and never be carried out. Give `manage_owners` to at least two people (`staff-grants.md`).

## `20270104000009` and `20270104000010` (finding a business for a staff action)

Run both before the new API: `POST /v1/business-lookups` uses them. An older API works on them unchanged, and no data is moved.

## `20270104000011` and `20270104000012` (telling the other Owners after a number's move)

Run both before the new API: after a move it reads the numbers to text through them. Without them the move still happens, and the other Owners are not told. An older API works on them unchanged, and no data is moved.

## `20270104000013` (role-change requests stay open for seven days)

Run it before the new API and worker: asking again after seven days writes the status it adds. Start the new worker before the new API: an older worker has no consumer for `role_change.expired`, so the replaced request's approval would stay `pending` (it still can't be decided). An older API and worker work on the migration unchanged, and no data is moved. Requests already waiting count from when they were made, so one older than seven days can no longer be approved once the new API runs; ask for it again.

## `20270104000014` and `20270104000015` (refunds of a Restaurant bill)

Run both before the new API and worker: the new API reads the new tables whenever it shows a bill. Start the new worker before the new API. An older worker has no consumer for `bill_refund.requested`, `bill_refund.executed` or a decided `bill_refund`, and publishes them as done: the refund would get no approval, never become authorized, or never be counted. Do not ask for a bill refund until no old worker is running. If one was paid out while an old worker ran, rebuild that day (`POST /v1/reports/rebuild`). An older API and worker work on the migrations unchanged, and no data is moved. `20270104000014` locks `report_counted` and `20270104000015` `approval_requests` while each checks its rows, so run them when shops are quiet.

## Order

1. Stop every worker (all of them, not one). The outbox keeps what is undelivered. Stop the API too when an entry above says so (`20270102000000` does).
2. Run `migrate`.
3. Start the new workers. They deliver what waited.
4. Start the new API.

Do not ask to suspend or remove an Owner until step 3 is done and no old worker is running. If one did run, withdraw the stuck request (`POST /v1/role-change-requests/{id}/withdraw`) and ask again.

Do not create an organization, or let an owner accept a founding claim, until step 3 is done and no old worker is running.

Do not ask for a Transit ticket refund until step 3 is done and no old worker is running.

Do not run a rebuild (`POST /v1/reports/rebuild`) until step 3 is done and no old worker is running. If one did run, rebuild the days it delivered events for.

## Who checks it

Whoever deploys, and the deploy record names the workers stopped and started. No code can check for an old worker.
