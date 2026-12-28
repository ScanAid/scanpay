# Deploy order when a migration changes what the worker writes

**Status: a requirement, not a rehearsed procedure.** Rehearsing it on staging is G1 evidence still to be collected (06 §4). Until then treat the steps as the rule and the rehearsal as owed.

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

## `20261227000001` (shared `founding_claims`) is a fifth

ScanPay now registers businesses: `POST /v1/organizations` writes `organization.created` **v2**, which names a founding claim and no founder, and the owner's acceptance writes `founding_claim.accepted` v1, which the worker turns into the founding Owner membership. A worker built before this change has no consumer for `founding_claim.accepted`, so it marks the event delivered and nothing makes the owner a member: the organization is left with no Owner, and the claim is already accepted, so the owner can't accept again. A new worker never redelivers a delivered event.

If that happens, no repair command exists yet: a database administrator resets that event for delivery (`published_at` and `attempts` cleared on its `shared.outbox_events` row, as the schema owner) once only new workers run, and the deploy record says which organization and why.

## `20261227000010` (shared connect references) changes what the API calls

This one concerns the API, not the worker. Slice 2b replaces `shared.enroll_device` with a version that takes the branch's connect reference, a name and a kind, and drops the old one. An API built before it answers `500` when a terminal tries to enroll, until the new API is running; every other request works. Codes issued before the migration are cancelled (they were 10 characters and can't match). Run the migration and start the new API close together, and don't ask anyone to connect a till in between.

## Order

1. Stop every worker (all of them, not one). The outbox keeps what is undelivered.
2. Run `migrate`.
3. Start the new workers. They deliver what waited.
4. Start the new API.

Do not ask to suspend or remove an Owner until step 3 is done and no old worker is running. If one did run, withdraw the stuck request (`POST /v1/role-change-requests/{id}/withdraw`) and ask again.

Do not create an organization, or let an owner accept a founding claim, until step 3 is done and no old worker is running.

Do not run a rebuild (`POST /v1/reports/rebuild`) until step 3 is done and no old worker is running. If one did run, rebuild the days it delivered events for.

## Who checks it

Whoever deploys, and the deploy record names the workers stopped and started. No code can check for an old worker.
