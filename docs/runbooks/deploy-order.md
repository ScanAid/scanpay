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

## Order

1. Stop every worker (all of them, not one). The outbox keeps what is undelivered.
2. Run `migrate`.
3. Start the new workers. They deliver what waited.
4. Start the new API.

Do not ask to suspend or remove an Owner until step 3 is done and no old worker is running. If one did run, withdraw the stuck request (`POST /v1/role-change-requests/{id}/withdraw`) and ask again.

Do not run a rebuild (`POST /v1/reports/rebuild`) until step 3 is done and no old worker is running. If one did run, rebuild the days it delivered events for.

## Who checks it

Whoever deploys, and the deploy record names the workers stopped and started. No code can check for an old worker.
