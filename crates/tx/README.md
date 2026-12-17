# scanpay-tx

The transaction primitives from 05 §4 (TX-1 to TX-12; Draft 0.1, Proposed): the only way domain code reaches PostgreSQL. TX-12 item 1 (decided 17 Dec 2026) puts them in this small crate, which depends on sqlx and `scanpay-types` only, never on `crates/infra/*`.

**Built (17 Dec 2026), test first:**

- `domain::*`: one sealed marker per domain (ADR-012). Only this crate holds the `SET LOCAL ROLE <domain>_producer` statements.
- `Authenticated`: who is calling, from server-side records only. It has no public constructor yet; tests use `for_tests` behind the `test-support` feature.
- `ReadTx<D>`: begins the transaction `READ ONLY`, then sets the producer role, `transaction_timeout` (5 s, Proposed) and the organization and user context, all `SET LOCAL`. `fetch_scalar` runs a query; `finish` commits; dropping the handle rolls back.

**Tests:**

- `tests/read_tx.rs`, against real PostgreSQL with the real roles: the producer role, the context and timeout, row-level security by organization, `shr_16` (no writes), `tx_05` (a pooled connection comes back with no role and no context, after commit or drop) and `tx_02` (the login role alone reads nothing). Needs `SCANPAY_TEST_ADMIN_URL`; recreates the database `scanpay_tx_test` and adds a probe table in the support schema.
- `tests/boundaries.rs`, on every `cargo test`: `tx_09` (no domain crate sets the role or tenant context in its SQL) and no infra dependency from a domain crate or this one.

**Not built yet** (OPEN-CODE):

- Authentication and authorization (TX-2 steps 1 and 6, TX-5): they need shared's device and session tables and organization's membership view. Until then no production code can build an `Authenticated`, so no handle opens outside tests.
- `CommandTx` (TX-2, TX-7 to TX-9): it needs the command-key, audit and outbox tables.
- More query methods than `fetch_scalar`: added test first when a domain needs them.
