# Deploy order when a migration changes what the worker writes

**Status: a requirement, not a rehearsed procedure.** Rehearsing it on staging is G1 evidence still to be collected (06 §4). Until then treat the steps as the rule and the rehearsal as owed.

## Why

The API and the worker refuse to start on a schema that is *behind* their build, but a binary built *before* a migration keeps running against a schema that is *ahead* of it (the database is "newer than the build", which is only warned about). Most migrations are harmless for an old binary. A migration that adds a rule the old code does not know about is not.

## `20261225000004` (retail `report_counted`) is one of those

The report totals are written by two things that must take turns: the worker's counting of each sale, return and refund, and an Owner's rebuild of one day. Both now take the organization's lock and mark what they count. A worker built before this migration does neither. If it is still delivering events when a rebuild runs, it can count a sale the rebuild has already counted, and the reports overstate sales until that day is rebuilt again.

## Order

1. Stop every worker (all of them, not one). The outbox keeps what is undelivered.
2. Run `migrate`.
3. Start the new workers. They deliver what waited.
4. Start the new API.

Do not run a rebuild (`POST /v1/reports/rebuild`) until step 3 is done and no old worker is running. If one did run, rebuild the days it delivered events for.

## Who checks it

Whoever deploys, and the deploy record names the workers stopped and started. No code can check for an old worker.
