# scanpay-tx

The transaction primitives from 05 §4 (TX-1 to TX-12; Draft 0.1, Proposed): the only way domain code reaches PostgreSQL. TX-12 item 1 (decided 17 Dec 2026) puts them in this small crate, which depends on sqlx and `scanpay-types` only, never on `crates/infra/*`.

**Built (17 Dec 2026), test first:**

- `domain::*`: one sealed marker per domain (ADR-012). Only this crate holds the `SET LOCAL ROLE <domain>_producer` statements.
- `Authenticated`: who is calling, from server-side records only. It has no public constructor yet; tests use `for_tests` behind the `test-support` feature.
- `ReadTx<D>`: begins the transaction `READ ONLY`, then sets the producer role, `transaction_timeout` (5 s, Proposed) and the organization and user context, all `SET LOCAL`. `fetch_scalar` runs a query; `finish` commits; dropping the handle rolls back.
- `authenticate`: an `AccessToken` (32 to 128 URL-safe characters, Proposed with session issue; never in `Debug` output) resolves to a `SignedIn` user and session through `shared.session_by_access_token`, only while the session is live and the user `active`. Only the SHA-256 hash is sent. `SignedIn::organization()` gives the `Authenticated` context once `select_organization` has bound one (R-01).
- `AuthTx`: for sign-in steps, which come before any user context: runs as `shared_producer` with no organization context ever, looks up through the `shared_auth` functions, and may set `app.user_id` once (`act_as_user`) for writes under RLS. Tests in `tests/auth_tx.rs`.
- `CommandTx<Shared>::run_before_organization`: the runner for commands that come before any organization (`create_organization`). It owns every step of TX-2: producer role, timeout, a server-generated organization id and the user as context; authorization (the user is `active`, or `user_held`); the user-scoped command key, then a savepoint; the handler; then the audit record, the events (caused by the command key) and the key's outcome in one transaction. A replay returns the stored outcome; a different request is `IdempotencyConflict`; a business refusal is rolled back to the savepoint and stored; an authorization refusal is not stored. Serialization failures and deadlocks rerun the command, at most 3 attempts with 10 to 49 ms of jitter (Proposed). The handler gets only the handle (`execute`, `fetch_scalar`), so it has nothing else to call (R-09). It returns a `HandlerFuture`, a boxed `Send` future that borrows only the handle (18 Dec 2026): stable Rust can't require an async closure's future to be `Send`, and HTTP handlers must be. So a handler owns its inputs (clone them in; an `Arc` for anything shared with the caller); `tests/command_tx.rs` checks the runner's future is `Send`.

**Tests:**

- `tests/read_tx.rs`, against real PostgreSQL with the real roles: the producer role, the context and timeout, row-level security by organization, `shr_16` (no writes), `tx_05` (a pooled connection comes back with no role and no context, after commit or drop) and `tx_02` (the login role alone reads nothing). Needs `SCANPAY_TEST_ADMIN_URL`; recreates the database `scanpay_tx_test` and adds a probe table in the support schema.
- `tests/command_tx.rs`, against real PostgreSQL: authentication (live, unknown, expired and held tokens; no token text in `Debug`), `shr_04` (concurrent duplicates run once), `shr_05`, `shr_06`, the idempotency conflict, another user's identical key, `shr_07` and `tx_08` (an outbox or audit failure rolls back the business change and the key), `tx_11` (a forced `40001` reruns with one effect), `user_held`, `shr_19` (full envelope) and `tx_05`. `tx_01` is a compile-fail doc test in `src/lib.rs`: a handle has no public constructor.
- `testing` (feature `test-support`, tests only): a disposable migrated database, a `scanpay_app` pool and seeded users. `SCANPAY_TEST_ADMIN_URL` comes from the environment, else the workspace `.env` (`admin_url_from`, tested in `tests/test_support.rs`). It is here because only this crate may set roles; the shared crate's tests use it.
- `tests/boundaries.rs`, on every `cargo test`: `tx_09` (no domain crate sets the role or tenant context in its SQL) and no infra dependency from a domain crate or this one.

**Not built yet** (OPEN-CODE):

- Organization-scoped commands and authorization inside an organization (TX-5): they need organization's membership view and the DEC-31 permission mapping. Until then no production code builds an `Authenticated` with permissions checked.
- POS authentication (device credential and cashier session): devices and cashier sessions wait for ADR-018.
- Refusal audit records (TX-8, R-05) and audited business refusals: they need an organization; the first organization-scoped command brings them.
- More query methods than `execute` and `fetch_scalar`: added test first when a domain needs them.
